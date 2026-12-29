"""One continuous public receiver with independent UTC file rotation. No venue writes."""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import importlib
import json
import os
import ssl
import sys
import time
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from . import pair_basis_capture_chain as chain
    from . import pair_basis_public_fees as fees
    from . import pair_basis_public_fx as fx
    from . import pair_basis_public_fx_capture as spot
    from . import pair_basis_public_queue as xyz
    from .pair_basis_evidence import _unique, canonical, digest, require
else:
    import pair_basis_capture_chain as chain
    import pair_basis_public_fees as fees
    import pair_basis_public_fx as fx
    import pair_basis_public_fx_capture as spot
    import pair_basis_public_queue as xyz
    from pair_basis_evidence import _unique, canonical, digest, require

REGISTRATION = "37f5d6de49a07de0776d4bbd55cd777f9efe8eb3a03e2d8bbc20858e4c1ff575"
OPEN = 1799020800000
CUTOFF = 1823212800000
MS = 1_000_000
MODULES = (
    "capture_chain",
    "custody",
    "continuous",
    "arcus_stream",
    "public_fx",
    "public_fx_capture",
    "public_fees",
    "public_queue",
    "evidence",
)


def tooling() -> str:
    root = Path(__file__).parent
    return digest({name: hashlib.sha256((root / f"pair_basis_{name}.py").read_bytes()).hexdigest() for name in MODULES})


class SpotSink(spot.Recorder):
    def __init__(self, tape):
        self.tape, self.index = tape, 0

    def write(self, kind, venue=None, quote=None, reason=None, receipt=None):
        wall, mono = receipt or (time.time_ns(), time.monotonic_ns())
        self.tape.emit(
            "fx",
            {
                "index": self.index,
                "kind": kind,
                "venue": venue,
                "quote": quote,
                "reason": reason,
                "received_ns": wall,
                "received_mono_ns": mono,
                "available_ns": time.time_ns(),
            },
        )
        self.index += 1


class DepthSink:
    def __init__(self, tape, name):
        self.tape, self.name = tape, name

    def write(self, payload):
        self.tape.emit(self.name, chain.decode(payload))
        return len(payload)


def probe_quote(wire):
    """Extra independent best level of books5. Never alters the registered bbo-tbt stream."""
    p = json.loads(wire, object_pairs_hook=_unique)
    arg = p["arg"]
    require(arg["channel"] == "books5" and arg["instId"] in fx.MARKETS["okx"])
    if p.get("event") == "subscribe":
        return None
    require("event" not in p and p.get("action", "snapshot") == "snapshot")
    (r,) = p["data"]
    require(r["ts"].isdigit() and len(r["ts"]) == 13)
    q = dict(
        market=arg["instId"],
        source_ns=int(r["ts"]) * MS,
        sequence=r["seqId"],
        bid=r["bids"][0][0],
        ask=r["asks"][0][0],
        bid_qty=r["bids"][0][1],
        ask_qty=r["asks"][0][1],
    )
    fx._validate("okx", q)
    return q


async def probe(tape, connect, tls):
    delay = 1
    while True:
        try:
            async with connect(
                spot.SOCKETS["okx"],
                ssl=tls,
                proxy=None,
                close_timeout=1,
                ping_interval=10,
                ping_timeout=5,
                max_size=262144,
            ) as ws:
                await ws.send(
                    canonical(dict(op="subscribe", args=[dict(channel="books5", instId=i) for i in fx.MARKETS["okx"]]))
                )
                while True:
                    raw = await asyncio.wait_for(ws.recv(), 20)
                    stamp, tick = time.time_ns(), time.monotonic_ns()
                    q = probe_quote(raw)
                    if q is not None:
                        tape.emit(
                            "probe",
                            dict(
                                kind="quote",
                                quote=q,
                                received_ns=stamp,
                                received_mono_ns=tick,
                                available_ns=time.time_ns(),
                            ),
                        )
                        delay = 1
        except Exception:
            if tape.failed:
                raise
            tape.emit("probe", dict(kind="gap", available_ns=time.time_ns()))
            await asyncio.sleep(delay)
            delay = min(30, delay * 2)


async def regular_frames(ws, wire, writer, tape):
    # Explicit application-level liveness. A pong carries no market information.
    loop = asyncio.get_running_loop()
    opened = loop.time()
    outstanding = None
    while True:
        limit = 5 if outstanding is None else outstanding + 5 - loop.time()
        if limit <= 0:
            raise TimeoutError
        try:
            raw = await asyncio.wait_for(ws.recv(), limit)
        except TimeoutError:
            if outstanding is not None or len(wire.acks) != 20:
                raise
            await ws.send('{"method":"ping"}')
            outstanding = loop.time()
            tape.emit("health", dict(kind="ping", available_ns=time.time_ns()))
            continue
        clocks = time.time_ns(), time.monotonic_ns()
        if json.loads(raw, object_pairs_hook=_unique) == {"channel": "pong"}:
            require(outstanding is not None)
            tape.emit("health", dict(kind="pong", available_ns=time.time_ns()))
            outstanding = None
            continue
        rows = wire.decode(raw, (clocks[0] + MS - 1) // MS)
        require(all(r.get("source_ms", 0) * MS <= clocks[0] for r in rows))
        ready = time.time_ns(), time.monotonic_ns()
        for row in rows:
            if row["kind"] == "ack":
                wire.acks[row["coin"], row["channel"]] = (ready[0] + MS - 1) // MS
            writer.emit(row, clocks, ready)
        if loop.time() - opened > 10:
            require(len(wire.acks) == 20)


async def regular(tape, until, connect, tls):
    writer = xyz.Writer(DepthSink(tape, "regular"))
    writer.emit(dict(kind="start"))
    delay, books, loop = 1, {}, asyncio.get_running_loop()
    while loop.time() < until:
        wire = xyz.Wire()
        wire.books = books
        try:
            async with asyncio.timeout_at(until):
                async with connect(
                    xyz.ENDPOINT, ssl=tls, proxy=None, open_timeout=8, close_timeout=1, max_size=2**21, max_queue=8
                ) as ws:
                    writer.emit(dict(kind="connected"))
                    for coin in xyz.COINS:
                        for channel in xyz.CHANNELS:
                            await ws.send(
                                canonical({"method": "subscribe", "subscription": {"type": channel, "coin": coin}})
                            )
                    await regular_frames(ws, wire, writer, tape)
        except Exception as exc:
            if tape.failed:
                raise
            if loop.time() >= until:
                break
            reason = (
                "idle"
                if isinstance(exc, TimeoutError)
                else (
                    "invalid_frame"
                    if isinstance(exc, (ValueError, LookupError, ArithmeticError, TypeError))
                    else "socket_error"
                )
            )
            writer.emit(dict(kind="gap", reason=reason))
            if len(wire.acks) == 20:
                delay = 1
            await asyncio.sleep(max(0, min(delay, until - loop.time())))
            delay = min(30, delay * 2)
    writer.emit(dict(kind="end"))


async def fee_snapshot(tape):
    record = await asyncio.to_thread(fees.capture)
    fees.check_record(record)
    tape.emit("fees", dict(kind="snapshot", snapshot=record, available_ns=time.time_ns()))
    return record["slot_ms"]


async def periodic(tape, until, previous):
    # Use the same >=5 minute publication lag as the frozen standalone sampler.
    loop = asyncio.get_running_loop()
    while loop.time() < until:
        due = (previous + fees.HOUR + 300_000) / 1000
        delay = max(0.1, due - time.time())
        if loop.time() + delay >= until:
            return
        await asyncio.sleep(delay)
        previous = await fee_snapshot(tape)


def clock(tape, kind):
    tape.emit("clock", dict(kind=kind, available_ns=time.time_ns()))


async def heartbeat(tape, until):
    loop = asyncio.get_running_loop()
    while loop.time() < until:
        clock(tape, "tick")
        await asyncio.sleep(min(1, max(0, until - loop.time())))


async def observe(tape, seconds, deadline_ms=None):
    arcus = importlib.import_module((__package__ + "." if __package__ else "") + "pair_basis_arcus_stream")
    connect = importlib.import_module("websockets.asyncio.client").connect
    tls = ssl.create_default_context(cafile=importlib.import_module("certifi").where())
    previous = await fee_snapshot(tape)
    sink = SpotSink(tape)
    loop = asyncio.get_running_loop()
    if deadline_ms is not None:
        require(time.time_ns() // MS < OPEN)
        seconds = (deadline_ms - time.time_ns() // MS) / 1000
    until = loop.time() + seconds
    clock(tape, "begin")
    sink.write("start")
    async with asyncio.TaskGroup() as group:
        sockets = [group.create_task(spot.listen(venue, sink, connect, tls)) for venue in spot.SOCKETS]
        sockets.append(group.create_task(probe(tape, connect, tls)))
        group.create_task(xyz.collect(xyz.Writer(DepthSink(tape, "fast")), seconds, fast=True))
        group.create_task(regular(tape, until, connect, tls))
        group.create_task(arcus.capture(until, lambda value: tape.emit("arcus", value)))
        group.create_task(periodic(tape, until, previous))
        group.create_task(heartbeat(tape, until))
        await asyncio.sleep(max(0, until - loop.time()))
        clock(tape, "end")
        for task in sockets:
            task.cancel()
    sink.write("end")
    await fee_snapshot(tape)


def capture(path: Path, seconds: int, rotate: int, authority=None):
    os.umask(0o077)
    now = time.time_ns() // MS
    if authority is None:
        require(type(seconds) is int and 1 <= seconds <= 86400 and now + (seconds + 1800) * 1000 < OPEN)
        approval, deadline = None, None
    else:
        from importlib import import_module

        custody = import_module((__package__ + "." if __package__ else "") + "pair_basis_custody")
        approval = custody.check_assignment(*authority, now, tooling())
        require(OPEN - 86400000 <= now < OPEN - 600000 and rotate == 900)
        deadline = CUTOFF + 360000
    tape = chain.Writer(path, REGISTRATION, tooling(), rotate, approval)
    try:
        asyncio.run(observe(tape, seconds, deadline))
        require(tooling() == chain.load(path / "header.json")["tooling"])
        return dict(**tape.finish(), live_authorized=False, scorable=False, independent_receipt=None)
    except BaseException:
        tape.abort()
        raise


def main():
    arg = argparse.ArgumentParser(description=__doc__)
    arg.add_argument("--output", required=True, type=Path)
    arg.add_argument("--seconds", required=True, type=int)
    arg.add_argument("--rotate", type=int, default=900)
    a = arg.parse_args()
    try:
        print(canonical(capture(a.output, a.seconds, a.rotate)))
    except Exception:
        raise SystemExit("observation_incomplete") from None


if __name__ == "__main__":
    main()
