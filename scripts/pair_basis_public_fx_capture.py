"""Bounded public WebSocket spot BBO recorder. No accounts, credentials or remote writes."""

from __future__ import annotations

import argparse
import asyncio
import importlib
import os
import ssl
import sys
import time
from pathlib import Path
from typing import IO

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from .pair_basis_evidence import canonical, require
    from .pair_basis_public_fx import MARKETS, _summarize, decode
else:
    from pair_basis_evidence import canonical, require
    from pair_basis_public_fx import MARKETS, _summarize, decode

SOCKETS = {"kraken": "wss://ws.kraken.com/v2", "okx": "wss://ws.okx.com/ws/v5/public"}


def subscribe(venue: str) -> str:
    require(venue in MARKETS)
    if venue == "kraken":
        return canonical(
            dict(
                method="subscribe",
                params=dict(channel="ticker", symbol=MARKETS[venue], event_trigger="bbo", snapshot=True),
            )
        )
    return canonical(dict(op="subscribe", args=[dict(channel="bbo-tbt", instId=m) for m in MARKETS[venue]]))


class Recorder:
    def __init__(self, f: IO[bytes]):
        self.file = f
        self.index = 0
        self.flushed = time.monotonic_ns()

    def write(self, kind: str, venue=None, quote=None, reason=None, receipt=None) -> None:
        rx, mono = receipt or (time.time_ns(), time.monotonic_ns())
        row = {
            "index": self.index,
            "kind": kind,
            "venue": venue,
            "quote": quote,
            "reason": reason,
            "received_ns": rx,
            "received_mono_ns": mono,
            "available_ns": time.time_ns(),
        }
        data = (canonical(row) + "\n").encode()
        try:
            require(self.file.write(data) == len(data), "short_write")
            self.index += 1
            if mono - self.flushed >= 1_000_000_000 or kind in ("disconnect", "end"):
                self.file.flush()
                os.fsync(self.file.fileno())
                self.flushed = mono
        except OSError as exc:
            # A failed disk write invalidates the entire tape. Never reconnect through it.
            raise RuntimeError("fx_storage_failed") from exc


async def listen(venue: str, recorder: Recorder, connect, tls: ssl.SSLContext) -> None:
    delay = 1
    while True:
        channel = None
        reason = "transport"
        try:
            channel = await connect(
                SOCKETS[venue],
                ssl=tls,
                proxy=None,
                open_timeout=8,
                close_timeout=1,
                max_size=262144,
                max_queue=16,
                ping_interval=10,
                ping_timeout=5,
            )
            await channel.send(subscribe(venue))
            recorder.write("connect", venue)
            while True:
                async with asyncio.timeout(15):
                    wire = await channel.recv()
                    received = time.time_ns(), time.monotonic_ns()
                try:
                    quote = decode(venue, wire)
                except (ValueError, LookupError, TypeError, AttributeError, RecursionError, ArithmeticError):
                    reason = "bad_message"
                    break
                if quote:
                    recorder.write("quote", venue, quote, receipt=received)
                    delay = 1
        except asyncio.CancelledError:
            reason = "stopped"
            raise
        except TimeoutError:
            reason = "timeout"
        except Exception as exc:
            if not isinstance(exc, (OSError, EOFError)) and type(exc).__module__.split(".")[0] != "websockets":
                raise
            reason = "closed" if channel is not None else "transport"
        finally:
            try:
                recorder.write("disconnect", venue, reason=reason)
            finally:
                if channel is not None:
                    await channel.close()
        await asyncio.sleep(delay)
        delay = min(delay * 2, 30)


async def collect(directory: Path, seconds: int) -> dict:
    require(type(seconds) is int and seconds > 0)
    connect = importlib.import_module("websockets.asyncio.client").connect
    tls = ssl.create_default_context()
    if not tls.cert_store_stats()["x509_ca"]:
        tls.load_verify_locations(cafile=importlib.import_module("certifi").where())
    directory.mkdir(mode=0o700)
    with (directory / "events.ndjson").open("xb") as f:
        recorder = Recorder(f)
        recorder.write("start")
        async with asyncio.TaskGroup() as group:
            tasks = [group.create_task(listen(v, recorder, connect, tls)) for v in SOCKETS]
            await asyncio.sleep(seconds)
            for t in tasks:
                t.cancel()
        recorder.write("end")
    summary = _summarize(directory)
    with (directory / "manifest.json").open("x") as f:
        f.write(canonical(summary) + "\n")
        f.flush()
        os.fsync(f.fileno())
    return summary


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--seconds", required=True, type=int)
    args = parser.parse_args()
    try:
        report = asyncio.run(collect(args.output, args.seconds))
    except Exception:
        raise SystemExit("fx_capture_incomplete") from None
    print(canonical(report))
    if not report["valid_ms"]:
        raise SystemExit(2)
