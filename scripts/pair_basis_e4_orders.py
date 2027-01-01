"""Private AF_UNIX order receiver. Never initiates a stop, lookup, order or cancellation."""

from __future__ import annotations

import argparse
import math
import os
import socket
import stat
import struct
import sys
import time
from collections import defaultdict
from pathlib import Path

if __package__:
    from . import pair_basis_e4_collector as meter
    from .pair_basis_evidence import HEX64, canonical, natural, require
else:
    import pair_basis_e4_collector as meter
    from pair_basis_evidence import HEX64, canonical, natural, require

SCHEMA = "pair_basis_e4_orders_v1"
ORDER = struct.Struct("!4sQQQBBBBQQ")
MARK = struct.Struct("!4sQB")
MAX_FRAMES = 4096


def decode(frame: bytes, start: int, now: int) -> tuple:
    if len(frame) == MARK.size:
        magic, ns, phase = MARK.unpack(frame)
        require(magic == b"AE44" and start <= ns <= now and phase in range(1, 6))
        return ns, phase
    require(len(frame) == ORDER.size)
    magic, seq, attempt, ns, code, slot, leg, phase, qty, filled = ORDER.unpack(frame)
    require(magic == b"AE43" and seq and start <= attempt <= ns <= now)
    require(code in (2, 12) and slot < 38 and leg <= 1 and phase in range(1, 7))
    if phase < 5:
        require(qty == filled == 0)
    else:
        require(0 < qty and filled <= qty and math.gcd(qty, filled) == 1)
    return ns, phase, seq, attempt, code, slot, leg, qty, filled


def _events(record: dict) -> tuple[list, dict]:
    """Parse the channel without asserting successful exit or order completion."""
    require(record["schema"] == SCHEMA and natural(record["errors"], zero=True) == 0)
    require(HEX64.fullmatch(record["boot_domain"]) and HEX64.fullmatch(record["runner_epoch_digest"]))
    require(record["clock"] == "CLOCK_MONOTONIC")
    start, end = natural(record["start_ns"]), natural(record["end_ns"])
    frames = record["frames"]
    require(isinstance(frames, list) and 0 < len(frames) <= MAX_FRAMES and start < end)
    marks, groups = [], defaultdict(list)
    previous = start
    for item in frames:
        require(set(item) == {"received_ns", "frame_hex"})
        now, raw = natural(item["received_ns"]), item["frame_hex"]
        require(previous <= now <= end and isinstance(raw, str) and len(raw) in (2 * ORDER.size, 2 * MARK.size))
        previous = now
        row = decode(bytes.fromhex(raw), start, now)
        if len(row) == 2:
            marks.append(row)
        else:
            groups[row[2]].append(row)
    require(all(a[0] < b[0] for a, b in zip(marks, marks[1:], strict=False)))
    for group in groups.values():
        require(all(row[2:7] == group[0][2:7] for row in group))
        require(all(a[0] <= b[0] for a, b in zip(group, group[1:], strict=False)))
    return marks, groups


def replay(record: dict) -> tuple[list, dict]:
    marks, groups = _events(record)
    require([phase for _, phase in marks] == [1, 4, 5, 2], "unverified_stop")
    for group in groups.values():
        phases = [r[1] for r in group]
        require(phases in ([1, 5], [1, 2, 6], [1, 3, 6], [1, 4, 6]), "missing_terminal")
        require(marks[0][0] <= group[0][3] and group[-1][0] < marks[1][0])
    return [ns for ns, _ in marks], groups


def _message(listener: socket.socket, pid: int, uid: int, limit: int) -> tuple[bytes, int]:
    cred = meter.wire.CRED
    data, control, flags, _ = listener.recvmsg(limit, socket.CMSG_SPACE(cred.size))
    now = time.monotonic_ns()
    require(not flags and len(control) == 1)
    level, kind, token = control[0]
    require(level == socket.SOL_SOCKET and kind == vars(socket)["SCM_CREDENTIALS"])
    require(len(token) == cred.size and cred.unpack(token)[:2] == (pid, uid))
    return data, now


def _receive(listener: socket.socket, pid: int, uid: int, start: int) -> tuple[dict, int]:
    data, now = _message(listener, pid, uid, ORDER.size)
    row = decode(data, start, now)
    return dict(received_ns=now, frame_hex=data.hex()), row[1] if len(row) == 2 else 0


def _identity(path: Path, *, http: bool = False, witness: bool = False) -> tuple[int, int, str, str]:
    roster = meter.wire.inventory()
    cg, pid, _ = roster[meter.UNITS[0]]
    tick = meter._start_ticks(pid)
    require(meter.wire.members(roster)[cg, pid] == meter.UNITS[0])
    uid = Path(f"/proc/{pid}").stat().st_uid
    boot = meter._boot_domain()
    channel = "ALEPH_E4_HTTP_SOCKET" if http else "ALEPH_E4_ORDER_SOCKET"
    if witness:
        channel = "ALEPH_E4_WITNESS_SOCKET"
    require(meter._proc_env_value(pid, channel) == (True, str(path)))
    others = ["ALEPH_E4_SOCKET"]
    if http or witness:
        others.extend(("ALEPH_E4_ORDER_SOCKET", "ALEPH_E4_BOUNDARY_SOCKET"))
    if witness:
        others.append("ALEPH_E4_HTTP_SOCKET")
    paths = {path}
    for key in others:
        readable, target = meter._proc_env_value(pid, key)
        if not witness and key == "ALEPH_E4_BOUNDARY_SOCKET" and readable and target is None:
            continue  # A legacy AE41/43 runner may not support AE45.
        require(readable and target and os.path.isabs(str(target)))
        resolved = Path(str(target)).resolve()
        require(resolved not in paths)
        paths.add(resolved)
    require(roster == meter.wire.inventory() and meter._start_ticks(pid) == tick)
    return pid, uid, boot, meter.runner_epoch_digest(boot, pid, tick)


class _SenderWatch:
    """A queued packet can outlive a sender. A returning PID is never the original sender."""

    def __init__(self, pid: int, boot: str, epoch: str):
        self.pid, self.boot, self.epoch = pid, boot, epoch
        self.gone = False

    def matches(self) -> bool:
        try:
            tick = meter._start_ticks(self.pid)
        except FileNotFoundError:
            self.gone = True
            return True
        return not self.gone and meter.runner_epoch_digest(self.boot, self.pid, tick) == self.epoch


def _listen(
    path: Path, seconds: int, identity: tuple[int, int, str, str], gid: int, *, full_window: bool = False
) -> dict:
    pid, uid, boot, epoch = identity
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as listener:
        listener.setsockopt(socket.SOL_SOCKET, vars(socket)["SO_PASSCRED"], 1)
        listener.bind(str(path))
        inode = path.lstat()
        try:
            path.chmod(0o600)
            inode = meter.wire._align_socket_group(path, inode, gid)
            path.chmod(0o620)
            sender = _SenderWatch(pid, boot, epoch)
            if full_window:
                require(sender.matches() and not sender.gone)
            start = time.monotonic_ns()
            until = start + seconds * 1_000_000_000
            frames: list[dict] = []
            errors = 0
            quiet_after_exit = False
            while (now := time.monotonic_ns()) < until:
                if len(frames) + errors >= MAX_FRAMES:
                    errors += 1
                    break
                listener.settimeout(min(1.0, (until - now) / 1_000_000_000))
                try:
                    frame, mark = _receive(listener, pid, uid, start)
                except TimeoutError:
                    if not sender.matches():
                        errors += 1
                        break
                    if sender.gone and not full_window:
                        break
                    quiet_after_exit = sender.gone
                    continue
                except ValueError:
                    errors += 1
                    if full_window:
                        break
                    continue
                if quiet_after_exit or not sender.matches():
                    errors += 1
                    break
                frames.append(frame)
                if not full_window and mark in (2, 3):
                    until = min(until, time.monotonic_ns() + 1_000_000_000)
            finish = time.monotonic_ns()
            if boot != meter._boot_domain():
                errors += 1
            return dict(
                schema=SCHEMA,
                boot_domain=boot,
                runner_epoch_digest=epoch,
                start_ns=start,
                end_ns=finish,
                clock="CLOCK_MONOTONIC",
                frames=frames,
                errors=errors,
            )
        finally:
            if os.path.lexists(path) and stat.S_ISSOCK(inode.st_mode) and os.path.samestat(path.lstat(), inode):
                path.unlink()


def collect(path: Path, seconds: int, output: Path, *, full_window: bool = False) -> dict:
    require(sys.platform == "linux" and 1 <= natural(seconds) <= 3600)
    require(path.is_absolute() and path.parent.resolve() == path.parent and path != output)
    directory = path.parent.stat()
    require(directory.st_uid == os.geteuid() and not directory.st_mode & 0o027 and not os.path.lexists(path))
    identity = _identity(path)
    with os.fdopen(meter._open_private(output), "w") as dst:
        record = _listen(path, seconds, identity, directory.st_gid, full_window=full_window)
        dst.write(canonical(record) + "\n")
        dst.flush()
        os.fsync(dst.fileno())
    result = dict(
        status="INCOMPLETE_EVIDENCE",
        live_authorized=False,
        received=len(record["frames"]),
        errors=record["errors"],
        complete_orders=0,
    )
    try:
        _, groups = replay(record)
        result["complete_orders"] = len(groups)
    except ValueError:
        pass
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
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
        print(canonical(collect(args.socket, args.seconds, args.output, full_window=args.full_window)))
    except (OSError, LookupError, TypeError, ValueError, meter.subprocess.SubprocessError):
        print('{"status":"capture_failed","live_authorized":false}')
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
