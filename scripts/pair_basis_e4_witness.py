"""Receive AE47 on a dedicated Linux socket and preserve its own receipt clock.

Header time is sampled once by the runner. The second transport can detect
disagreement or loss, but cannot attest the venue, clean exit or inventory.
"""

from __future__ import annotations

import socket
import struct
from pathlib import Path
from typing import NamedTuple

if __package__:
    from . import pair_basis_e4_http as http
    from . import pair_basis_e4_orders as orders
    from .pair_basis_evidence import natural, require
else:
    import pair_basis_e4_http as http
    import pair_basis_e4_orders as orders
    from pair_basis_evidence import natural, require

SCHEMA = "pair_basis_e4_witness_v1"
HEADER = struct.Struct("!4sQQQQBBBBBBH")
GET, POST = 1, 2
UNBOUND, PLACEMENT, RECEIPT = 0, 1, 2


class Witness(NamedTuple):
    seq: int
    attempt_ns: int
    observed_ns: int
    parent_seq: int
    kind: int
    method: int
    endpoint: int
    scope: int
    slot: int
    leg: int
    status: int


def decode(data: bytes, now: int) -> Witness:
    require(len(data) == HEADER.size)
    magic, *fields = HEADER.unpack(data)
    row = Witness(*fields)
    require(magic == b"AE47" and row.seq and 0 < row.attempt_ns <= row.observed_ns <= now)
    require(row.kind in http.KINDS.get(row.endpoint, ()) and 100 <= row.status <= 599)
    require(row.method == (POST if row.endpoint in (1, 4) else GET))
    if row.scope == UNBOUND:
        require(row.parent_seq == 0 and row.slot == row.leg == 255)
    else:
        require(row.slot < 38 and row.leg <= 1)
        if row.scope == PLACEMENT:
            require(row.parent_seq == row.seq and row.endpoint == 1)
        else:
            require(row.scope == RECEIPT and 0 < row.parent_seq < row.seq and row.endpoint == 2)
    return row


def replay(record: dict) -> dict[int, Witness]:
    return http._replay(record, SCHEMA, HEADER.size, decode)


def _scope(row: Witness, events: dict, groups: dict, begin: int, cancel: int) -> bool:
    """Return True only for an already bound order GET dispatched after a gap."""
    if row.scope == UNBOUND:
        require(row.seq not in groups and row.endpoint != 1)
        return False
    parent = events[row.parent_seq]
    require(parent.scope == PLACEMENT and (parent.slot, parent.leg) == (row.slot, row.leg))
    if row.scope == RECEIPT:
        require(row.seq not in groups and parent.status in (200, 202))
        require(parent.observed_ns <= row.attempt_ns)
    group = groups[row.parent_seq]
    require(group[0][3:7] == (parent.attempt_ns, parent.kind, row.slot, row.leg))
    require(begin <= parent.attempt_ns <= group[0][0] <= parent.observed_ns <= row.observed_ns < cancel)
    if len(group) > 1:
        if row.scope == RECEIPT and group[1][1] in (2, 3) and row.attempt_ns > group[1][0]:
            # A failed lookup may end at the gap and still provide a 429
            # diagnostic. A phase 6 claim needs a distinct, earlier response.
            if len(group) == 3:
                require(row.observed_ns < group[2][0])
            return True
        require(row.observed_ns <= group[1][0])
    if row.status == 429:
        require(len(group) > 1 and group[1][1] == 4)
    return False


def compare(record: dict, start: int, end: int, attempts: dict) -> dict:
    """Check header identity, including a failed stop with no terminal.

    This comparison never substitutes for orders.replay, independent faults,
    supervisor coverage, authoritative account checks or journal evidence.
    """
    diag = record["meter"]["diagnostics"]
    for key in ("orders", "http", "witness"):
        side = record[key]
        require(all(side[k] == diag[k] for k in ("boot_domain", "runner_epoch_digest", "clock")))
        require(natural(side["start_ns"]) <= start < end <= natural(side["end_ns"]))
    first, second = http.replay(record["http"]), replay(record["witness"])
    marks, groups = orders._events(record["orders"])
    phases = [phase for _, phase in marks]
    require(phases in ([1], [1, 3], [1, 4], [1, 4, 5], [1, 4, 5, 2], [1, 4, 5, 3]))
    require(start <= marks[0][0] <= marks[-1][0] <= end)
    begin, cancel = marks[0][0], marks[1][0] if len(marks) > 1 else end
    for seq, group in groups.items():
        # A failed stop can still supply a checked submission and gap.
        # Never make these shorter sequences valid order terminals.
        stages = [r[1] for r in group]
        require(stages in ([1], [1, 5], [1, 2], [1, 3], [1, 4], [1, 2, 6], [1, 3, 6], [1, 4, 6]))
        require(attempts[seq] == (group[0][3], group[0][4]))
        require(begin <= group[0][3] and group[-1][0] < cancel)

    # Start times can differ between receivers. Retain requests pending at
    # startup as context. A pending response crossing the stop is a gap.
    pending = {seq for channel in (first, second) for seq, row in channel.items()
               if row.attempt_ns < start <= row.observed_ns}
    late_429 = {seq for channel in (first, second) for seq, row in channel.items()
                if row.attempt_ns > end and row.status == 429}
    headers = {seq: row for seq, row in first.items() if start <= row.attempt_ns <= end}
    events = {seq: row for seq, row in second.items() if start <= row.attempt_ns <= end}
    expected = {seq for seq, (_, kind) in attempts.items() if orders.meter.wire.KINDS[kind][0] == "arcus"}
    require(set(headers) == set(events) == expected)
    counts = dict(matching_headers=len(events), pending_at_stop=len(pending), late_429=len(late_429),
                  http_carry_in=sum(r.attempt_ns < record["http"]["start_ns"] for r in first.values()),
                  witness_carry_in=sum(r.attempt_ns < record["witness"]["start_ns"] for r in second.values()),
                  same_runner=True, third_party_verified=False)
    for scope in ("placement", "receipt", "unbound"):
        counts[scope] = counts[scope + "_429"] = 0
    last_lookup: dict[int, Witness] = {}
    recovery: dict[int, Witness] = {}
    for seq, row in events.items():
        require(attempts[seq] == (row.attempt_ns, row.kind) and row.observed_ns <= end)
        require(headers[seq] == http.Response(seq, row.attempt_ns, row.observed_ns, row.kind, row.endpoint, row.status))
        if _scope(row, events, groups, begin, cancel):
            # The only transport retry is before headers. Two responses
            # cannot both be the single post-gap recovery probe.
            require(row.parent_seq not in recovery, "ambiguous_recovery")
            recovery[row.parent_seq] = row
        elif row.scope == RECEIPT:
            last = last_lookup.get(row.parent_seq)
            if last is None or last.seq < seq:
                last_lookup[row.parent_seq] = row
        category = ("unbound", "placement", "receipt")[row.scope]
        counts[category] += 1
        if row.status == 429:
            counts[category + "_429"] += 1
    # The live Arcus IOC path cannot report a synchronous positive fill
    # from the POST alone. The receipt lookup must belong to that placement.
    counts["direct_fills_without_receipt"] = sum(
        seq not in last_lookup or not http.may_prove_full_read(last_lookup[seq].status)
        for seq, group in groups.items()
        if group[0][4] == 12 and group[-1][1] == 5 and group[-1][8] > 0
    )
    # A history read without a known order ID has no AE47 parent. Neither
    # its proximity nor a pre-gap receipt can attest to the recovered order.
    counts["recovery_reads"] = len(recovery)
    # The current shutdown timeout drops the whole submit future. Even if
    # a header arrived earlier, no acknowledged order ID survives phase 3.
    counts["deadline_recovery_reads"] = sum(groups[seq][1][1] == 3 for seq in recovery)
    counts["recoveries_without_receipt"] = sum(
        seq not in recovery or not http.may_prove_full_read(recovery[seq].status)
        for seq, group in groups.items()
        if group[0][4] == 12 and group[-1][1] == 6 and group[1][1] in (2, 3)
    )
    return counts


def _receive(listener: socket.socket, pid: int, uid: int, start: int) -> dict:
    data, received = orders._message(listener, pid, uid, HEADER.size)
    require(decode(data, received).observed_ns >= start)
    return dict(received_ns=received, frame_hex=data.hex())


def collect(path: Path, seconds: int, output: Path) -> dict:
    return http._collect(path, seconds, output, schema=SCHEMA, receive=_receive, witness=True)


if __name__ == "__main__":
    raise SystemExit(http._main(collect, __doc__))
