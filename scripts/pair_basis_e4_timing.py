"""External supervisor timestamps. No signal, trading or account operations.

Only the trusted sender can record the original dispatch interval. A callback
or a service state transition does not establish when a stop was sent.
Archiving a successful return still requires independent provenance review.
"""

from __future__ import annotations

import hashlib
import os
import re
import select
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path

if __package__:
    from . import pair_basis_e4_collector as meter
    from . import pair_basis_e4_orders as orders
    from .pair_basis_evidence import HEX64, canonical, natural, require
else:
    import pair_basis_e4_collector as meter
    import pair_basis_e4_orders as orders
    from pair_basis_evidence import HEX64, canonical, natural, require

SCHEMA = "pair_basis_e4_timing_v1"
SIGNALS = ("SIGINT", "SIGTERM")
WRITE_NS = 30_000_000_000
VERIFY_NS = 40_000_000_000


def _identity(pid: int, invocation: str, *, after_epoch: str | None = None) -> tuple[str, str, int, int]:
    require(pid > 1 and pid != os.getpid() and re.fullmatch("[a-f0-9]{32}", invocation))
    state = meter._runner_state()
    require(state["ExecMainPID"] == str(pid) and state["Restart"] == "no")
    require(os.path.samefile("/proc/self/ns/time", "/proc/1/ns/time"))
    boot = meter._boot_domain()
    if after_epoch is None:
        require(state["MainPID"] == str(pid) and state["InvocationID"] == invocation)
        require(state["ActiveState"] == "active" and state["SubState"] == "running")
        require(os.path.samefile("/proc/self/ns/time", f"/proc/{pid}/ns/time"))
        epoch = meter.runner_epoch_digest(boot, pid, meter._start_ticks(pid))
    else:
        active = state["ActiveState"]
        require(active in ("active", "deactivating", "inactive"))
        if active == "active":
            require(state["MainPID"] == str(pid) and state["InvocationID"] == invocation)
        else:
            require(state.get("InvocationID", "") in ("", invocation))
        try:
            tick = meter._start_ticks(pid)
        except FileNotFoundError:
            epoch = after_epoch
        else:
            require(os.path.samefile("/proc/self/ns/time", f"/proc/{pid}/ns/time"))
            epoch = meter.runner_epoch_digest(boot, pid, tick)
    started = natural(int(state["ExecMainStartTimestampMonotonic"]))
    return boot, epoch, started, natural(int(state["NRestarts"]), zero=True)


@contextmanager
def dispatch_interval(*, output: Path, pid: int, invocation: str, signal_name: str) -> Iterator[Callable[[], None]]:
    """Bracket one independently authorized synchronous send from its own process.

    The sender calls the yielded marker once, immediately on syscall success.
    No marker, exception, operator pause, changed identity or dead pidfd may be
    repaired later using a runner timestamp. An empty file is incomplete.
    """
    require(signal_name in SIGNALS and natural(pid) > 1)
    pinned = vars(os)["pidfd_open"](pid, 0)
    try:
        poller = select.poll()
        poller.register(pinned, select.POLLIN)
        identity = _identity(pid, invocation)
        boot, epoch, _, _ = identity
        replies: list[int] = []

        def returned() -> None:
            replies.append(time.monotonic_ns())
            require(len(replies) == 1)

        with os.fdopen(meter._open_private(output), "wb") as f:
            require(not poller.poll(0))
            before = time.monotonic_ns()
            yield returned
            require(len(replies) == 1 and before <= replies[0] < before + WRITE_NS)
            require(identity == _identity(pid, invocation, after_epoch=epoch))
            row = dict(schema=SCHEMA, clock="CLOCK_MONOTONIC", boot_domain=boot, runner_epoch_digest=epoch,
                       invocation_digest=hashlib.sha256(invocation.encode("ascii")).hexdigest(),
                       signal_name=signal_name, before_ns=before, after_ns=replies[0], delivered=True)
            f.write((canonical(row) + "\n").encode("ascii"))
            f.flush()
            os.fsync(f.fileno())
    finally:
        os.close(pinned)


def completion_upper(record: dict) -> int:
    """The verified receiver and the same-process exit each bound application completion."""
    side = record["orders"]
    terminal, = [
        natural(f["received_ns"]) for f in side["frames"]
        if len(f["frame_hex"]) == 2 * orders.MARK.size
        and orders.decode(bytes.fromhex(f["frame_hex"]), side["start_ns"], f["received_ns"])[1] == 2
    ]
    # systemd truncates to microseconds. Never round a late proof down.
    exit_ns = natural(record["meter"]["diagnostics"]["runner_exit_ns"])
    return min(terminal, exit_ns // 1000 * 1000 + 999)


def compare(trial: dict, record: dict) -> dict:
    """Validate a sender's bounds alongside the independently received frames."""
    stamp = record["timing"]
    require(set(stamp) == {"schema", "clock", "boot_domain", "runner_epoch_digest", "invocation_digest",
                           "signal_name", "before_ns", "after_ns", "delivered"})
    require(stamp["schema"] == SCHEMA and stamp["signal_name"] in SIGNALS and stamp["delivered"] is True)
    require(HEX64.fullmatch(stamp["invocation_digest"]) and stamp["clock"] == "CLOCK_MONOTONIC")
    diag = record["meter"]["diagnostics"]
    require(all(stamp[k] == diag[k] for k in ("clock", "boot_domain", "runner_epoch_digest")))
    start, after = natural(stamp["before_ns"]), natural(stamp["after_ns"])
    upper = completion_upper(record)
    require(start == natural(trial["stop_ns"]) <= after <= upper < start + VERIFY_NS)
    require(after < start + WRITE_NS)
    runner, = [s for s in trial["streams"] if s["source"] == 0]
    writes = {r["seq"] for r in runner["events"] if start <= r["ns"] <= trial["verified_ns"] and r["kind"] == "order"}
    arrivals: dict[int, int] = {}
    for packet in record["meter"]["window"]["frames"]:
        if natural(packet["source"], zero=True) != 0:
            continue
        magic, seq, _, _, _ = meter.wire.FRAME.unpack(bytes.fromhex(packet["frame_hex"]))
        if magic == b"AE41" and seq in writes:
            require(seq not in arrivals)
            arrivals[seq] = natural(packet["received_ns"])
    require(writes and writes == arrivals.keys())
    last = max(arrivals.values())
    require(start <= last < start + WRITE_NS)
    return dict(dispatch_span_ns=after - start, last_order_received_ns=last - start,
                completion_upper_ns=upper - start, provenance_verified=False)
