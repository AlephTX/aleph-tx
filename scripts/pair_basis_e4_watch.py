"""Independent stop journal witness. Read only the 38 files held by the current service.

Check private file identities and immutable prefixes on the host. Expose no
session ID, symbol, path, quantity, side or order ID in operator output.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import stat
import subprocess
import time
import tomllib
from pathlib import Path

if __package__:
    from . import pair_basis_e4_collector as meter
    from .pair_basis_e4_journal import journal_proof
    from .pair_basis_evidence import _unique, canonical, digest, natural, require
else:
    import pair_basis_e4_collector as meter
    from pair_basis_e4_journal import journal_proof
    from pair_basis_evidence import _unique, canonical, digest, natural, require

MAX_BYTES = 512 * 1024 * 1024
LIMIT = 1024 * 1024


def _regular(path: Path):
    require(path.is_absolute() and path.resolve() == path)
    require(not re.search(r"(?i)w4[1-3]|sealed|holdout", str(path)))
    return os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb")


def _held(pid: int) -> set[tuple[int, int]]:
    keys = set()
    for fd in Path(f"/proc/{pid}/fd").iterdir():
        try:
            info = fd.stat()
        except FileNotFoundError:
            continue
        if stat.S_ISREG(info.st_mode):
            keys.add((info.st_dev, info.st_ino))
    return keys


def _snapshot(path: Path, budget: int) -> tuple[tuple[int, int], bytes]:
    with _regular(path) as f:
        st = os.fstat(f.fileno())
        require(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and 0 < st.st_size <= budget)
        content = f.read(st.st_size)
        require(len(content) == st.st_size and content.endswith(b"\n"))
        return (st.st_dev, st.st_ino), content


def _active_header(blob: bytes, name: str) -> dict:
    for line in reversed(blob.splitlines()):
        require(len(line) <= LIMIT)
        row = json.loads(line, object_pairs_hook=_unique)
        require(row["event"] not in ("clean_shutdown", "shutdown_unverified", "recovery_reconciled"))
        if row["event"] == "session_start":
            require(row["symbol"] == name and row["track"] == "track02_pair_basis_portfolio")
            natural(row["session_epoch"])
            return row
    raise ValueError("no_active_session")


class JournalWatch:
    def __init__(self, root: Path, portfolio: Path, pid: int):
        self.root = root
        self.path = portfolio
        self.raw_config = _snapshot(portfolio, LIMIT)
        self.config = tomllib.loads(self.raw_config[1].decode())
        self.names = [slot["pair_id"].strip() for slot in self.config["pairs"]]
        require(len(set(self.names)) == len(self.names) == 38)
        held = _held(pid)
        budget = MAX_BYTES
        self.prefix = []
        keys = set()
        for name in self.names:
            require(re.fullmatch(r"[a-zA-Z0-9_-]+", name))
            key, blob = _snapshot(root / (name + ".journal.jsonl"), budget)
            require(key in held and key not in keys)
            keys.add(key)
            budget -= len(blob)
            header = _active_header(blob, name)
            self.prefix.append((key, len(blob), hashlib.sha256(blob).digest(), digest(header)))
        require(keys <= _held(pid))
        self.anchor_ns = time.monotonic_ns()

    def _slots(self):
        budget = MAX_BYTES
        for name, (key, count, prefix, _) in zip(self.names, self.prefix, strict=True):
            current, blob = _snapshot(self.root / (name + ".journal.jsonl"), budget)
            require(current == key and len(blob) > count and hashlib.sha256(blob[:count]).digest() == prefix)
            budget -= len(blob)
            # The service cannot have switched sessions, even if the next one also ended cleanly.
            for line in blob[count:].splitlines():
                require(len(line) <= LIMIT)
                require(json.loads(line, object_pairs_hook=_unique)["event"] != "session_start")
            yield name, blob.splitlines()

    def finish(self, boot: str, epoch: str, exited: int) -> dict:
        require(self.raw_config == _snapshot(self.path, LIMIT))
        require(self.anchor_ns < exited <= time.monotonic_ns())
        proof = journal_proof(self._slots(), portfolio=self.config)
        venues = []
        for slot in self.config["pairs"]:
            buckets = {}
            for leg in ("primary", "hedge"):
                venue = slot.get(leg + "_venue", self.config["base"][leg]["venue"])
                require(venue in ("hyperliquid", "trade_xyz", "entropy", "arcus"))
                buckets[leg] = "arcus" if venue == "arcus" else "hl"
            venues.append(buckets)
        return dict(
            proof,
            runner_epoch_digest=epoch,
            boot_domain=boot,
            anchor_ns=self.anchor_ns,
            exit_ns=exited,
            sessions_digest=digest(dict(headers=[p[-1] for p in self.prefix])),
            venue_buckets=venues,
        )


def watch(root: Path, portfolio: Path, output: Path, seconds: int):
    require(1 <= natural(seconds) <= 3600 and not os.path.lexists(output))
    roster = meter.wire.inventory()
    _, pid, invocation = roster[meter.UNITS[0]]
    ticks = meter._start_ticks(pid)
    obs = meter.Recorder(meter.wire.members(roster), time.monotonic_ns())
    obs.boot = meter._boot_domain()
    obs._started(pid, ticks, invocation)
    witness = JournalWatch(root, portfolio, pid)
    require(ticks == meter._start_ticks(pid))
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            require(ticks == meter._start_ticks(pid))
        except FileNotFoundError:
            # Allow the service manager to account for the exact original exit.
            time.sleep(1)
            obs._exited(time.monotonic_ns())
            require(obs.boot == meter._boot_domain() and obs.epoch and obs.exit_ns)
            assert obs.epoch is not None and obs.exit_ns is not None
            result = witness.finish(obs.boot, obs.epoch, obs.exit_ns)
            obs._exited(time.monotonic_ns())
            with os.fdopen(meter._open_private(output), "w") as dst:
                dst.write(canonical(result) + "\n")
                dst.flush()
                os.fsync(dst.fileno())
            return
        time.sleep(1)
    raise ValueError("no_witnessed_exit")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--journal-dir", type=Path, required=True)
    parser.add_argument("--portfolio", type=Path, required=True)
    parser.add_argument("--seconds", type=int, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        watch(args.journal_dir, args.portfolio, args.output, args.seconds)
    except (OSError, LookupError, TypeError, ValueError, AttributeError, RecursionError, subprocess.SubprocessError):
        print('{"status":"incomplete_journal","live_authorized":false}')
        return 2
    print('{"status":"journal_recorded","live_authorized":false}')
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
