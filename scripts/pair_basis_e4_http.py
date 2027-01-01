"""Private, passive runner HTTP header receiver. Never sends a request or initiates a stop.

AE46 records the response to one actual AE41 attempt, without a URL, order ID,
body or credentials. No response is inferred from a missing datagram, a pool
wait, an error message, or the order channel's limited-receipt phase.
"""

from __future__ import annotations

import argparse
import os
import socket
import stat
import struct
import sys
import time
from pathlib import Path
from typing import NamedTuple

if __package__:
    from . import pair_basis_e4_collector as meter
    from . import pair_basis_e4_orders as orders
    from .pair_basis_evidence import HEX64, canonical, natural, require
else:
    import pair_basis_e4_collector as meter
    import pair_basis_e4_orders as orders
    from pair_basis_evidence import HEX64, canonical, natural, require

SCHEMA = "pair_basis_e4_http_v1"
HEADER = struct.Struct("!4sQQQBBH")
# POST placeOrder, GET order, other GET, other POST, GET rateLimit.
KINDS = {1: (12,), 2: (4,), 3: (4, 5, 7), 4: (6, 12, 13, 14, 15), 5: (4,)}


class Response(NamedTuple):
    seq: int
    attempt_ns: int
    observed_ns: int
    kind: int
    endpoint: int
    status: int


def decode(data: bytes, now: int) -> Response:
    require(len(data) == HEADER.size)
    magic, *fields = HEADER.unpack(data)
    row = Response(*fields)
    require(magic == b"AE46" and row.seq and 0 < row.attempt_ns <= row.observed_ns <= now)
    require(row.kind in KINDS.get(row.endpoint, ()) and 100 <= row.status <= 599)
    return row


def _replay(record: dict, schema: str, size: int, decoder) -> dict:
    require(set(record) == {
        "schema", "errors", "clock", "boot_domain", "runner_epoch_digest", "start_ns", "end_ns", "frames"
    })
    require(record["schema"] == schema and natural(record["errors"], zero=True) == 0)
    require(HEX64.fullmatch(record["boot_domain"]) and HEX64.fullmatch(record["runner_epoch_digest"]))
    require(record["clock"] == "CLOCK_MONOTONIC")
    start, end = natural(record["start_ns"]), natural(record["end_ns"])
    frames = record["frames"]
    require(isinstance(frames, list) and 0 < len(frames) <= meter.MAX_ATTEMPTS and start < end)
    previous = start
    responses = {}
    for item in frames:
        require(set(item) == {"received_ns", "frame_hex"})
        now, token = natural(item["received_ns"]), item["frame_hex"]
        require(previous <= now <= end and isinstance(token, str) and len(token) == 2 * size)
        previous = now
        row = decoder(bytes.fromhex(token), now)
        # Concurrent HTTP responses may arrive in a different order than attempts.
        # A request may already have been pending when the receiver started.
        # Keep its original attempt clock. Only an in-window attempt can be
        # credited to a stop, never an earlier request's delayed response.
        require(start <= row.observed_ns and row.seq not in responses)
        responses[row.seq] = row
    return responses


def replay(record: dict) -> dict[int, Response]:
    return _replay(record, SCHEMA, HEADER.size, decode)


def may_prove_full_read(status: int) -> bool:
    # Match the Arcus reader. Even decodable JSON from a 206 can be a
    # subset. A 200 still needs separate identity and payload evidence.
    return status == 200


def count_429(record: dict, start: int, end: int, attempts: dict) -> dict:
    """Count header and AE41 agreement even when the stop never reached a clean terminal."""
    http = record["http"]
    responses = replay(http)
    diag = record["meter"]["diagnostics"]
    require(all(http[k] == diag[k] for k in ("boot_domain", "runner_epoch_digest", "clock")))
    require(http["start_ns"] <= start < end <= http["end_ns"])
    summary = {method: dict(headers=0, attempt_bound=0, attempt_unbound=0) for method in ("GET", "POST")}
    summary["POST"]["placements"] = 0
    for seq, event in responses.items():
        if event.status != 429 or not start <= event.attempt_ns <= event.observed_ns <= end:
            continue
        counts = summary["POST" if event.endpoint in (1, 4) else "GET"]
        counts["headers"] += 1
        if event.endpoint == 1:
            counts["placements"] += 1
        bound = attempts.get(seq) == (event.attempt_ns, event.kind)
        counts["attempt_bound" if bound else "attempt_unbound"] += 1
    return summary


def observed_stage_gaps(schema: str, counts: dict, witness: dict | None = None) -> list[str]:
    """Current AE46 has no independent lifecycle/stop-scope witness for a 429."""
    gaps = []
    if schema == "pair_basis_e4_http_v1":
        # A real placement 429 fences Arcus reads immediately, including the
        # probe needed for AE43 phase 6. A fabricated [1, 4, 6] is not proof.
        if counts["POST"]["placements"]:
            gaps.append("unreachable_post_429")
        if counts["POST"]["headers"] > counts["POST"]["placements"]:
            gaps.append("unverified_other_post_429_stage")
        # A GET can be unrelated background work. Its endpoint and timestamp
        # alone cannot associate it with a particular stop operation.
        linked = witness["receipt_429"] if witness else 0
        if linked:
            gaps.append("unreachable_receipt_429_terminal")
        if counts["GET"]["headers"] > linked:
            gaps.append("unverified_get_429_stage")
    return gaps


def cross_check(record: dict, start: int, end: int, marks: list, rows: dict, frames: dict, groups: dict) -> dict:
    """Join to source-zero AE41 and AE43/44 only, never by proximity in time."""
    http = record["http"]
    responses = replay(http)
    require(all(http[k] == record["orders"][k] for k in ("boot_domain", "runner_epoch_digest")))
    require(http["start_ns"] <= start and http["end_ns"] >= end)
    limited = {}
    for seq, event in responses.items():
        if event.attempt_ns < start or event.attempt_ns > end:
            # An outstanding pre-stop request cannot be the stop's 429.
            require(seq not in rows and not (event.status == 429 and start <= event.observed_ns <= end))
            continue
        require(frames[seq] == (event.attempt_ns, event.kind) and event.observed_ns <= end)
        row = rows[seq]
        require(row["venue"] == "arcus")
        if event.endpoint in (2, 5):
            require(row["weight"] == 2, "arcus_lookup_or_pool_weight")
        if row["kind"] == "final_verify":
            # The account, positions and openOrders routes are all OtherRead.
            # AE41 alone cannot distinguish a lookup or pool probe at weight 2.
            require(event.endpoint == 3, "unexpected_final_read_endpoint")
        # A clean journal cannot cure a failed final sweep or a response
        # that arrived after the caller claimed the next phase had begun.
        if event.attempt_ns >= marks[1]:
            require(200 <= event.status < 300, "failed_final_http_response")
            if row["kind"] in ("final_cancel", "final_verify"):
                if event.endpoint == 4:
                    # An accepted cancel still needs a separate fresh listing.
                    require(event.status in (200, 202), "failed_final_cancel_ack")
                else:
                    require(may_prove_full_read(event.status), "incomplete_final_read")
            require(event.observed_ns <= (marks[2] if event.attempt_ns < marks[2] else marks[3]))
        if row["kind"] == "order":
            group = groups[seq]
            require(event.endpoint == 1 and group[0][0] <= event.observed_ns <= group[-1][0])
            if event.status == 429:
                require([r[1] for r in group] == [1, 4, 6] and event.observed_ns <= group[1][0])
        else:
            require(event.endpoint != 1)
            if event.status == 429:
                require(row["kind"] == "runner" and event.endpoint in (2, 3, 5))
        if event.status == 429:
            require(marks[0] <= event.attempt_ns <= event.observed_ns < marks[1])
            limited[seq] = (event.attempt_ns, event.observed_ns)
    expected = {}
    for fault in record["faults"]:
        if fault["outcome"] == "http_429":
            seq = natural(fault["seq"])
            require(seq not in expected)
            expected[seq] = (natural(fault["attempt_ns"]), natural(fault["observed_ns"]))
    require(limited == expected)
    # Even a legacy record supplying AE46 cannot hide the endpoint class
    # of its final reads. A 429 trial additionally needs every Arcus header
    # since there is no independent AE46 tail counter.
    require(all(seq in responses for seq, row in rows.items()
                if row["venue"] == "arcus" and (expected or row["kind"] == "final_verify")))
    placements = sum(responses[seq].endpoint == 1 for seq in limited)
    return {"GET": len(limited) - placements, "POST": placements}


def _receive(listener: socket.socket, pid: int, uid: int, start: int) -> dict | None:
    data, now = orders._message(listener, pid, uid, HEADER.size)
    response = decode(data, now)
    require(response.observed_ns >= start)
    return dict(received_ns=now, frame_hex=data.hex())


def _listen(
    listener: socket.socket,
    seconds: int,
    identity: tuple[int, int, str, str],
    *,
    schema: str = SCHEMA,
    receive=None,
    full_window: bool = False,
) -> dict:
    pid, uid, boot, epoch = identity
    if receive is None:
        receive = _receive
    sender = orders._SenderWatch(pid, boot, epoch)
    require(sender.matches() and not sender.gone)
    start = time.monotonic_ns()
    until = start + seconds * 1_000_000_000
    frames: list[dict] = []
    errors = 0
    quiet_after_exit = False
    while (now := time.monotonic_ns()) < until:
        if len(frames) + errors >= meter.MAX_ATTEMPTS:
            errors += 1
            break
        listener.settimeout(min(1.0, (until - now) / 1_000_000_000))
        try:
            frame = receive(listener, pid, uid, start)
            if frame is not None:
                if quiet_after_exit or not sender.matches():
                    errors += 1
                    break
                frames.append(frame)
        except TimeoutError:
            if not sender.matches():
                errors += 1
                break
            if sender.gone and not full_window:
                break
            quiet_after_exit = sender.gone
        except ValueError:
            errors += 1
            if full_window:
                break
    finish = time.monotonic_ns()
    if boot != meter._boot_domain():
        errors += 1
    return dict(
        schema=schema,
        boot_domain=boot,
        runner_epoch_digest=epoch,
        start_ns=start,
        end_ns=finish,
        clock="CLOCK_MONOTONIC",
        frames=frames,
        errors=errors,
    )


def _collect(
    path: Path, seconds: int, output: Path, *, schema: str, receive, witness: bool, full_window: bool = False
) -> dict:
    require(sys.platform == "linux" and 1 <= natural(seconds) <= 3600)
    require(path.is_absolute() and path.parent.resolve() == path.parent and path != output)
    require(not os.path.lexists(path))
    identity = orders._identity(path, http=not witness, witness=witness)
    with os.fdopen(meter._open_private(output), "wb") as dst, meter._boundary_socket(path) as listener:
        record = _listen(listener, seconds, identity, schema=schema, receive=receive, full_window=full_window)
        data = (canonical(record) + "\n").encode()
        info = os.fstat(dst.fileno())
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and stat.S_IMODE(info.st_mode) == 0o600)
        require(len(data) <= meter.MAX_BYTES)
        dst.write(data)
        dst.flush()
        os.fsync(dst.fileno())
    return dict(
        status="INCOMPLETE_EVIDENCE", live_authorized=False, received=len(record["frames"]), errors=record["errors"]
    )


def collect(path: Path, seconds: int, output: Path, *, full_window: bool = False) -> dict:
    return _collect(path, seconds, output, schema=SCHEMA, receive=_receive, witness=False, full_window=full_window)


def _main(collector, description: str | None) -> int:
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("--socket", type=Path, required=True)
    parser.add_argument("--seconds", type=int, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--full-window",
        action="store_true",
        help="Listen through the requested duration after runner exit. Does not prove clean exit.",
    )
    args = parser.parse_args()
    try:
        print(canonical(collector(args.socket, args.seconds, args.output, full_window=args.full_window)))
    except (OSError, LookupError, TypeError, ValueError, meter.subprocess.SubprocessError):
        print('{"status":"capture_failed","live_authorized":false}')
        return 2
    return 0


def main() -> int:
    return _main(collect, __doc__)


if __name__ == "__main__":
    raise SystemExit(main())
