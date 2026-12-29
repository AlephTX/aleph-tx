"""Read-only cost inputs and closing quotes for the local pre-window projection."""

from __future__ import annotations

import hashlib
import struct
from collections.abc import Iterator
from pathlib import Path

if __package__:
    from . import pair_basis_public_fx as fx
    from .pair_basis_cost_ledger_trace import LEGS, SLOTS, Market, boundaries
    from .pair_basis_evidence import amount, canonical, natural, require
    from .pair_basis_public_fees import parse
else:
    import pair_basis_public_fx as fx
    from pair_basis_cost_ledger_trace import LEGS, SLOTS, Market, boundaries
    from pair_basis_evidence import amount, canonical, natural, require
    from pair_basis_public_fees import parse

WIDTH = struct.Struct("<28d")


def _timestamp(v: float) -> int:
    require(v.is_integer() and 1 <= v < 2**53)
    return int(v)


def _book(path: Path, start: int, closes: list[int], count: int) -> dict[int, dict]:
    """Only the latest complete row is eligible, including resets and stale quotes."""
    latest: dict[int, dict] = {}
    require(path.stat().st_size == count * WIDTH.size)
    index = 0
    previous = start
    row = None

    def mark(close: int) -> None:
        if row is None or row[26] == -1:
            return
        require(row[26] in (0, 1, 2, 3))
        src, rx = _timestamp(row[1]), _timestamp(row[24])
        require(src <= rx <= previous < close)
        bid, _, ask, _ = [amount(str(x), positive=True) for x in row[2:6]]
        require(bid <= ask)
        latest[close] = dict(
            close_ms=close, source_ms=src, receipt_ms=rx, available_ms=previous, bid=str(bid), ask=str(ask)
        )

    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(WIDTH.size * 4096), b""):
            require(len(chunk) % WIDTH.size == 0)
            for current in WIDTH.iter_unpack(chunk):
                at = _timestamp(current[0])
                require(previous <= at < closes[-1])
                while at >= closes[index]:
                    mark(closes[index])
                    index += 1
                previous, row = at, current
    for close in closes[index:]:
        mark(close)
    return latest


def verify_files(directory: Path, expected_sha256: str) -> tuple[dict, list[Path]]:
    manifest = directory / "projection.json"
    require(not directory.is_symlink() and not manifest.is_symlink() and manifest.is_file())
    raw = manifest.read_bytes()
    require(hashlib.sha256(raw).hexdigest() == expected_sha256, "wrong_projection")
    doc = parse(raw)
    require(doc["scope"] == "diagnostic" and doc["scorable"] is False and doc["live_authorized"] is False)
    files = doc["files"]
    fee_count = sum(name.startswith("fee_") for name in files)
    require(fee_count > 0, "missing_rule_snapshot")
    fees = [f"fee_{n + 1}.json" for n in range(fee_count)]
    names = {"dual.ndjson", "fx/events.ndjson", "fx/manifest.json", *fees}
    for i in range(6, 16):
        names.update({f"{i}.{suffix}" for suffix in ("0.bin", "1.bin", "tr")})
    require(set(files) == names and not (directory / "fx").is_symlink())
    for name in sorted(names):
        target = directory / name
        require(target.is_file() and not target.is_symlink())
        with target.open("rb") as fh:
            require(hashlib.file_digest(fh, "sha256").hexdigest() == files[name], "projection_hash")
    return doc, [directory / name for name in fees]


def marks(directory: Path, doc: dict, trace: dict) -> dict[tuple[Market, int], dict]:
    start, end = natural(trace["start_ms"]), natural(trace["cutoff_ms"])
    require(start == doc["start_ms"] and end == doc["end_ms"] and start < end)
    require(trace["source"] == "probe" and len(trace["books"]) == len(SLOTS))
    require(all(isinstance(n, list) and len(n) == 2 for n in trace["books"]))
    closes = boundaries(start, end)
    result = {}
    for index, slot in enumerate(SLOTS):
        for j, leg in enumerate(LEGS):
            count = natural(trace["books"][index][j], zero=True)
            path = directory / f"{index + 6}.{j}.bin"
            for close, record in _book(path, start, closes, count).items():
                result[((slot, leg), close)] = record
    return result


def checked_fx(directory: Path, doc: dict) -> Iterator[dict]:
    """Rebuild Rust's numeric projection for every tick, including same-ms transitions."""
    proof = fx.verify(directory / "fx")
    h = hashlib.sha256()
    previous = None
    with (directory / "dual.ndjson").open("rb") as derived:
        for q in fx._lines(directory / "fx", fx.Stream(), h):
            now = q["available_ms"]
            if doc["start_ms"] <= now < doc["end_ms"]:
                ok = q["status"] == "ok"
                inputs = dict(
                    available_ms=now,
                    observed_ms=q["observed_ms"] or now,
                    primary_usd=float(q["primary_usd"]) if ok else 0,
                    hedge_usd=float(q["hedge_usd"]) if ok else 0,
                    worst_depeg_bps=float(q["worst_depeg_bps"]) if ok else None,
                )
                require(derived.readline() == (canonical(inputs) + "\n").encode(), "fx_derivation_mismatch")
                if previous is not None and previous["available_ms"] != now:
                    yield previous
                previous = q
        require(not derived.read(1) and h.hexdigest() == proof["events_sha256"], "fx_tape_changed")
        if previous is not None:
            yield previous
