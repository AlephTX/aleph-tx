"""Ordered, UTC-rotated, write-once local volumes for anonymous research events.

The final root must be pinned by a separate receiver. Local hashes alone do not
establish custody. An interrupted session can never be reopened as a continuation.
"""

from __future__ import annotations

import gzip
import hashlib
import os
import stat
import time
from collections.abc import Iterator
from pathlib import Path

if __package__:
    from .pair_basis_evidence import HEX64, canonical, digest, natural, require
else:
    from pair_basis_evidence import HEX64, canonical, digest, natural, require

SECOND = 10**9
DAY = 86400 * SECOND
MAX_ROW = 1 << 20
CHANNELS = {"clock", "fx", "fast", "regular", "arcus", "fees", "probe", "health"}
SCHEMA = "pair_basis_capture_chain_v1"


def encode(data: dict) -> bytes:
    return (canonical(data) + "\n").encode()


def decode(raw: bytes) -> dict:
    import json

    require(0 < len(raw) <= MAX_ROW)
    obj = json.loads(raw)
    require(isinstance(obj, dict) and encode(obj) == raw, "noncanonical_record")
    return obj


def regular(path: Path) -> None:
    st = path.lstat()
    require(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and not st.st_mode & 0o077, "unsafe_evidence")


def load(path: Path) -> dict:
    regular(path)
    require(path.stat().st_size <= MAX_ROW)
    return decode(path.read_bytes())


def store(path: Path, data: dict) -> None:
    raw = encode(data)
    require(len(raw) <= MAX_ROW)
    with open(path, "xb", opener=lambda p, flags: os.open(p, flags, 0o600)) as fp:
        require(fp.write(raw) == len(raw))
        fp.flush()
        os.fsync(fp.fileno())
    fd = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def sha(path: Path) -> str:
    regular(path)
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def validate_header(h: dict) -> int:
    require(set(h) == {"schema", "scope", "registration", "assignment", "rotate_seconds", "nonce", "tooling"})
    require(h["schema"] == SCHEMA and h["scope"] in ("diagnostic", "receiver"))
    for key in ("registration", "tooling", "nonce"):
        require(HEX64.fullmatch(h[key]))
    if h["scope"] == "diagnostic":
        require(h["assignment"] is None)
    else:
        require(HEX64.fullmatch(h["assignment"]))
    span = natural(h["rotate_seconds"]) * SECOND
    require(DAY % span == 0 and span <= 3600 * SECOND)
    return span


def seal(part: int, prev: str, period: int, start: int, end: int, count: int, content: str) -> dict:
    return dict(
        part=part, previous=prev, utc_bucket_ns=period, first_ns=start, last_ns=end, through=count, sha256=content
    )


class Writer:
    def __init__(self, path: Path, registration: str, tooling: str, rotate: int, assignment: str | None = None):
        header = dict(
            schema=SCHEMA,
            scope="receiver" if assignment else "diagnostic",
            registration=registration,
            tooling=tooling,
            rotate_seconds=rotate,
            nonce=os.urandom(32).hex(),
            assignment=assignment,
        )
        self.span = validate_header(header)
        path.mkdir(mode=0o700)
        self.path = path
        store(path / "header.json", header)
        self.root = digest(header)
        self.part = self.count = self.bucket = self.last = self.flushed = 0
        self.closed = False
        self.failed = False

    def _seal(self):
        self.gz.close()
        self.file.flush()
        os.fsync(self.file.fileno())
        self.file.close()
        meta = seal(self.part, self.root, self.bucket, self.first, self.last, self.count, sha(self.name))
        store(self.path / f"{self.part:08d}.json", meta)
        self.root = digest(meta)

    def emit(self, stream: str, event: dict) -> None:
        # Callbacks never await between decoding and publication. The extra
        # enqueue clock prevents a delayed callback from backdating an event.
        try:
            require(not self.failed and not self.closed and stream in CHANNELS)
            stamp, mono = time.time_ns(), time.monotonic_ns()
            require(self.last <= stamp and natural(event["available_ns"]) <= stamp, "clock_regression")
            bucket = stamp // self.span * self.span
            if not self.part or bucket != self.bucket:
                if self.part:
                    self._seal()
                self.part += 1
                self.bucket, self.first = bucket, stamp
                self.name = self.path / f"{self.part:08d}.gz"
                self.file = open(self.name, "xb", opener=lambda p, flags: os.open(p, flags, 0o600))
                self.gz = gzip.GzipFile(filename="", fileobj=self.file, mode="wb", compresslevel=1, mtime=0)
            self.count += 1
            self.last = stamp
            row = encode(dict(seq=self.count, ns=stamp, mono=mono, stream=stream, event=event))
            require(len(row) <= MAX_ROW and self.gz.write(row) == len(row))
            if mono - self.flushed >= SECOND:
                self.gz.flush()
                self.file.flush()
                os.fsync(self.file.fileno())
                self.flushed = mono
        except Exception:
            self.failed = True
            raise

    def finish(self) -> dict:
        require(not self.failed and not self.closed and self.part)
        self.closed = True
        self._seal()
        footer = dict(parts=self.part, events=self.count, root=self.root)
        store(self.path / "complete.json", footer)
        return footer

    def abort(self):
        self.failed = True
        if hasattr(self, "file") and not self.file.closed:
            self.gz.close()
            self.file.close()


def rows(path: Path, pinned_root: str | None = None) -> Iterator[dict]:
    """Consume in full before releasing derivatives. Never accept a dangling prefix."""
    require(not path.is_symlink() and path.is_dir() and not path.stat().st_mode & 0o077)
    header = load(path / "header.json")
    span = validate_header(header)
    prior = digest(header)
    footer = load(path / "complete.json")
    parts = natural(footer["parts"])
    require(parts <= 10**7 and sum(1 for _ in path.iterdir()) == 2 * parts + 2)
    if pinned_root is not None:
        require(footer["root"] == pinned_root, "untrusted_tail")
    count = last = mono = offset = bucket = 0
    for part in range(1, parts + 1):
        name = path / f"{part:08d}.gz"
        meta = load(path / f"{part:08d}.json")
        content = sha(name)
        require(meta["sha256"] == content and meta["previous"] == prior)
        first = 0
        with gzip.open(name, "rb") as f:
            while raw := f.readline(MAX_ROW + 1):
                row = decode(raw)
                require(set(row) == {"seq", "ns", "mono", "stream", "event"} and row["stream"] in CHANNELS)
                stamp, tick = natural(row["ns"]), natural(row["mono"])
                if not count:
                    offset = stamp - tick
                require(abs(stamp - tick - offset) <= 100_000_000 and stamp >= last and tick >= mono, "clock_step")
                require(natural(row["event"]["available_ns"]) <= stamp)
                if not first:
                    first = stamp
                    require(part == 1 or stamp // span * span == bucket + span, "skipped_volume")
                    bucket = stamp // span * span
                require(stamp // span * span == bucket)
                count += 1
                last, mono = stamp, tick
                require(natural(row["seq"]) == count)
                yield row
        require(first and meta == seal(part, prior, bucket, first, last, count, content))
        require(content == sha(name), "changed_volume")
        prior = digest(meta)
    require(footer == dict(parts=parts, events=count, root=prior))
    require(load(path / "header.json") == header and load(path / "complete.json") == footer)
