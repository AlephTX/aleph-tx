"""Reconstruct a queue join in memory from separately retained streams and an out-of-band receipt.

No source discovery, key generation, network or persistence of linked records. The
custodian and the truth of clock/coverage attestations must be checked externally.
"""

from __future__ import annotations

import hashlib
import json
import os
import stat
import time
from bisect import bisect_left, bisect_right
from collections import defaultdict
from pathlib import Path

if __package__:
    from .pair_basis_e4_watch import LIMIT, MAX_BYTES, _snapshot
    from .pair_basis_evidence import HEX64, _unique, digest, label, natural, require
    from .pair_basis_queue_join import _fields, _stage
    from .pair_basis_queue_wire import Lifecycle
else:
    from pair_basis_e4_watch import LIMIT, MAX_BYTES, _snapshot
    from pair_basis_evidence import HEX64, _unique, digest, label, natural, require
    from pair_basis_queue_join import _fields, _stage
    from pair_basis_queue_wire import Lifecycle

ROLES = ("dispatch", "orders", "fills", "market")


def _sha(blob):
    return hashlib.sha256(blob).hexdigest()


def _check_id(token):
    require(HEX64.fullmatch(token) and int(token, 16) != 0)
    return token


def tooling() -> str:
    """Bind the implementation used for interpretation, not just its human-readable version."""
    root = Path(__file__).parent
    modules = (
        "queue_sources",
        "queue_capture",
        "queue_wire",
        "queue_sample",
        "queue_join",
        "queue_calibration",
        "journal",
        "replay_market",
        "evidence",
        "e4_watch",
        "custody",
        "capture_chain",
    )
    return digest({name: _sha((root / f"pair_basis_{name}.py").read_bytes()) for name in modules})


def _verify(key, signature, statement):
    try:
        from cryptography.exceptions import InvalidSignature  # type: ignore[import-not-found]

        if __package__:
            from .pair_basis_custody import verify_signature
        else:
            from pair_basis_custody import verify_signature
    except ImportError:
        raise ValueError("signature_verification_unavailable") from None
    try:
        verify_signature(key, signature, statement)
    except InvalidSignature:
        raise ValueError("invalid_stream_signature") from None


def assignment(plan, review):
    return dict(
        schema="pair_basis_queue_assignment_v1",
        plan_sha256=review["plan_sha256"],
        portfolio_sha256=review["portfolio_sha256"],
        journal_collector=review["journal_collector"],
        reviewer=review["reviewer"],
        frozen_ms=plan["frozen_ms"],
    )


def attestation(plan_sha256, role, seal):
    return dict(schema="pair_basis_queue_attestation_v1", plan_sha256=plan_sha256, role=role, seal=seal)


def _attest(plan, review, signatures, authority):
    _fields(signatures, "authority reviewer journal_collector dispatch orders fills market")
    require(authority not in {review["reviewer"], review["journal_collector"], *plan["collectors"].values()})
    _verify(authority, signatures["authority"], assignment(plan, review))
    for role in (*ROLES, "journal_collector"):
        if role == "journal_collector":
            key, seal = review[role], dict(sha256=review["journals_sha256"])
        else:
            key, seal = plan["collectors"][role], review["streams"][role]
        _verify(key, signatures[role], attestation(review["plan_sha256"], role, seal))
    _verify(review["reviewer"], signatures["reviewer"], review)


def _decode(line):
    require(len(line) <= LIMIT)
    data = json.loads(line, object_pairs_hook=_unique)
    require(isinstance(data, dict))
    return data


def _private(path: Path, budget: int):
    key, content = _snapshot(path, budget)
    st = path.lstat()
    require(stat.S_ISREG(st.st_mode) and st.st_uid == os.geteuid() and not st.st_mode & 0o077)
    require((st.st_dev, st.st_ino) == key and len(content) == st.st_size)
    return key, content


def parse_plan(raw):
    plan = _decode(raw)
    _fields(
        plan,
        "schema origin frozen_ms start_ms split_ms end_ms horizon_ms max_book_age_ms max_delivery_ms "
        "min_days min_resting slots collectors tooling",
    )
    require(plan["schema"] == "pair_basis_queue_plan_v1" and plan["origin"] in ("controlled", "synthetic"))
    require(plan["tooling"] == tooling())
    return plan


class Tape:
    """Slice by observation time only. All delivered prints, including the tail, remain auditable."""

    def __init__(self, life, plan):
        self.life = life
        self.duration = natural(plan["horizon_ms"])
        self.tail = natural(plan["max_delivery_ms"])
        self.events = defaultdict(list)
        self.times = defaultdict(list)
        self.books = defaultdict(list)
        self.last = defaultdict(int)

    def append(self, now, row):
        _fields(row, "venue market kind raw")
        key = venue, market = label(row["venue"]), label(row["market"])
        require(venue in ("arcus", "hyperliquid", "trade_xyz", "entropy"))
        kind, raw = row["kind"], row["raw"]
        if kind == "book":
            _fields(raw, "source_ms fx_ms fx_usd bids asks")
            at = natural(raw["source_ms"]) * 1000
            event = dict(kind=kind, book=raw)
            require(self.last[key, kind] < at)
            self.books[key].append(len(self.events[key]))
        else:
            require(kind == "trade")
            event, at = self.life.trade(now, venue, market, raw)
            require(self.last[key, kind] <= at)
        # Validate across the whole tape before slicing so a late print
        # cannot be hidden just beyond the selected window.
        require(0 <= now - at // 1000 <= self.tail)
        self.last[key, kind] = at
        self.events[key].append(dict(event, available_ms=now))
        self.times[key].append(now)

    def window(self, order):
        arrival = order["arrival_ms"]
        horizon = arrival + self.duration
        through = horizon + self.tail
        key = (order["venue"], order["market"])
        times, books = self.times[key], self.books[key]
        before = bisect_left(times, arrival)
        stop = bisect_right(times, through)
        index = bisect_left(books, before)
        require(index > 0)
        first = books[index - 1]
        events = [dict(event, seq=i) for i, event in enumerate(self.events[key][first:stop], 1)]
        window = dict(
            client_id=order["client_id"],
            order_id=order["order_id"],
            market=key[1],
            venue=key[0],
            arrival_ms=arrival,
            horizon_ms=horizon,
            complete_through_ms=through,
            gap_free=True,
            events=events,
        )
        order["window_digest"] = digest(window)
        return window


class Sources:
    def __init__(
        self, root: Path, receipt: Path, authority: Path, config: bytes, snapshots, start: int, split: int, end: int
    ):
        self.authority, self.snapshots = authority, snapshots
        self.root, self.receipt = root, receipt
        self.start, self.split, self.end = start, split, end
        self.config_digest = _sha(config)
        self.seen = {}
        self.budget = MAX_BYTES

    def _read(self, file: Path, *, small=False):
        key, value = _private(file, min(self.budget, LIMIT) if small else self.budget)
        token = _sha(value)
        require(all(key != seen[0] and token != seen[2] for seen in self.seen.values()))
        self.seen[file] = (key, len(value), token)
        self.budget -= len(value)
        return value

    def _plan(self):
        require(self.root.is_absolute() and self.root.resolve() == self.root and self.root.is_dir())
        require(self.receipt.is_absolute() and not self.receipt.is_relative_to(self.root))
        st = self.root.stat()
        require(st.st_uid == os.geteuid() and not st.st_mode & 0o077)
        require(self.authority.is_absolute() and not self.authority.is_relative_to(self.root))
        authority = self._read(self.authority, small=True)
        require(len(authority) == 65)
        anchor = _check_id(authority[:-1].decode("ascii"))
        envelope = _decode(self._read(self.receipt, small=True))
        _fields(envelope, "statement signatures")
        review = envelope["statement"]
        _fields(
            review,
            "schema plan_sha256 portfolio_sha256 reviewed_ms journal_collector reviewer "
            "clock_evidence coverage_evidence proofs streams journals_sha256",
        )
        require(review["schema"] == "pair_basis_queue_receipt_v1" and review["portfolio_sha256"] == self.config_digest)
        journals = {name: sha.hex() for name, _, _, sha in self.snapshots}
        require(len(journals) == 38 and digest(journals) == review["journals_sha256"])
        require(self.end <= natural(review["reviewed_ms"]) <= time.time_ns() // 1_000_000)
        require(review["streams"].keys() == set(ROLES))
        identities = [review[k] for k in ("journal_collector", "reviewer", "clock_evidence", "coverage_evidence")]
        identities.extend(review["streams"][role]["collector"] for role in ROLES)
        require(len({_check_id(token) for token in identities}) == len(identities))
        raw = self._read(self.root / "plan.json", small=True)
        require(_sha(raw) == review["plan_sha256"])
        plan = parse_plan(raw)
        require(natural(plan["frozen_ms"]) <= self.start)
        require([natural(plan[k]) for k in ("start_ms", "split_ms", "end_ms")] == [self.start, self.split, self.end])
        require(plan["collectors"] == {role: review["streams"][role]["collector"] for role in ROLES})
        _attest(plan, review, envelope["signatures"], anchor)
        return plan, review

    def _events(self, role: str, review):
        seal = review["streams"][role]
        _fields(seal, "collector sha256 first_seq count begin_ms through_ms drops disconnects")
        begin, through = natural(seal["begin_ms"]), natural(seal["through_ms"])
        require(begin <= self.start < self.end <= through <= review["reviewed_ms"])
        require(natural(seal["drops"], zero=True) == natural(seal["disconnects"], zero=True) == 0)
        blob = self._read(self.root / (role + ".jsonl"))
        require(_sha(blob) == seal["sha256"])
        first = natural(seal["first_seq"])
        previous = begin
        count = 0
        for line in blob.splitlines():
            record = _decode(line)
            _fields(record, "role collector seq observed_ms data")
            require(record["role"] == role and record["collector"] == seal["collector"])
            require(natural(record["seq"]) == first + count)
            now = natural(record["observed_ms"])
            require(previous <= now <= through)
            count += 1
            previous = now
            yield now, record["data"]
        require(count == natural(seal["count"]))

    def rebuild(self, stamps):
        """Only journal IDs and local stamps are passed in. No journal outcomes or prices."""
        with _stage("missing_or_invalid_custody"):
            plan, review = self._plan()
        life = Lifecycle(stamps, self.split, self.end)
        with _stage("dispatch_source_gap"):
            for now, row in self._events("dispatch", review):
                life.dispatch(now, row)
        with _stage("terminal_source_gap"):
            for now, row in self._events("orders", review):
                life.order(now, row)
            require(life.terminal.keys() == stamps.keys())
        with _stage("market_source_gap"):
            tape = Tape(life, plan)
            for now, row in self._events("market", review):
                tape.append(now, row)
            admitted = [order for order in life.terminal.values() if order["admission"] == "resting"]
            windows = [tape.window(order) for order in admitted]
            slots = {order["symbol"]: plan["slots"][order["symbol"]] for order in admitted}
        with _stage("fill_source_gap"):
            fills = [life.fill(now, row) for now, row in self._events("fills", review)]
            life.check()
        base = {
            k: v for k, v in plan.items() if k not in ("schema", "collectors", "slots", "max_delivery_ms", "tooling")
        }
        return dict(
            base,
            schema="pair_basis_queue_join_v1",
            slots=slots,
            proofs=review["proofs"],
            orders=list(life.terminal.values()),
            fills=fills,
            windows=windows,
        )

    def recheck(self):
        require(len(self.seen) == len(ROLES) + 3)
        for file, (original, size, token) in self.seen.items():
            key, current = _private(file, size)
            require(key == original and len(current) == size and _sha(current) == token)
