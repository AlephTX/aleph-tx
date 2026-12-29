"""Opt-in Linux AE41/AE42 recorder. The meter cannot attest a fault, idle producer or clean exit.

Reserve a new private file and an unused socket. The on-disk window remains
incomplete until independent producer evidence is supplied to reaudit_window.
Never send the private record to stdout or infer an observed trial from it.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import socket
import stat
import struct
import subprocess
import sys
import time
from collections import Counter
from collections.abc import Iterator
from contextlib import contextmanager, nullcontext
from pathlib import Path

if __package__:
    from . import pair_basis_egress as wire
    from .pair_basis_e4_reaudit import _window
    from .pair_basis_egress_sample import UNITS, _proc_env_value, command
    from .pair_basis_evidence import canonical, natural, require
else:
    import pair_basis_egress as wire
    from pair_basis_e4_reaudit import _window
    from pair_basis_egress_sample import UNITS, _proc_env_value, command
    from pair_basis_evidence import canonical, natural, require

SCHEMA = "pair_basis_e4_collector_v1"
SCHEMA_V2 = "pair_basis_e4_collector_v2"
BOUNDARY = struct.Struct("!4sBQQQQ")
MAX_BOUNDARIES = 100_000
MAX_SOURCES = 256
MAX_ATTEMPTS = 100_000
MAX_BYTES = 32 * 1024 * 1024


def _sources(labels: list[str]) -> dict[str, int]:
    require(len(labels) == len(set(labels)) <= MAX_SOURCES and set(UNITS) <= set(labels), "invalid_roster")
    for label in labels:
        unit, _, child = label.partition("/")
        require(unit in UNITS and (label == unit or re.fullmatch(r"child-[1-9][0-9]{0,5}", child)), "invalid_label")
    runner = UNITS[0]
    return {label: i for i, label in enumerate([runner, *sorted(set(labels) - {runner})])}


def _boot_domain() -> str:
    # Correlate windows without exporting machine IDs, PIDs or systemd invocation IDs.
    boot = Path("/proc/sys/kernel/random/boot_id").read_bytes().strip()
    require(re.fullmatch(rb"[0-9a-f-]{36}", boot), "clock_domain_unknown")
    return hashlib.sha256(boot).hexdigest()


class ProcessExited(FileNotFoundError):
    """Raised when a watched PID has exited or become a zombie/dead task."""


def _start_ticks(pid: int) -> int:
    # Field 22 follows a parenthesized comm that can itself contain spaces and ')'.
    try:
        raw = Path(f"/proc/{pid}/stat").read_bytes()
    except ProcessLookupError as exc:
        raise ProcessExited("process_not_running") from exc
    fields = raw.rsplit(b")", 1)[1].split()
    if fields[0] in (b"Z", b"X", b"x"):
        raise ProcessExited("process_not_running")
    return natural(int(fields[19]))


def runner_epoch_digest(boot_domain: str, pid: int, start_ticks: int) -> str:
    """Bind a second independent receiver to the same boot and process lifetime."""
    require(re.fullmatch(r"[0-9a-f]{64}", boot_domain), "clock_domain_unknown")
    key = f"{boot_domain}:{natural(pid)}:{natural(start_ticks)}"
    return hashlib.sha256(key.encode("ascii")).hexdigest()


def _runner_state() -> dict[str, str]:
    fields = ("InvocationID,ActiveState,SubState,MainPID,Restart,NRestarts,Result,ExecMainPID,"
              "ExecMainStartTimestampMonotonic,ExecMainExitTimestampMonotonic,ExecMainCode,ExecMainStatus")
    raw = command("systemctl", "show", "-p", fields, UNITS[0] + ".service")
    return dict(line.split("=", 1) for line in raw.splitlines() if "=" in line)


class Recorder(wire.Observation):
    """Only validated frames from credential-attributed producers enter the private archive."""

    def __init__(self, roster: dict, start: int, capacity: int = MAX_ATTEMPTS, *, boundary_path: Path | None = None):
        require(1 <= natural(capacity) <= MAX_ATTEMPTS)
        super().__init__(roster, start, capacity)
        self.source_map = _sources(list(self.labels.values()))
        self.frames: list[dict] = []
        self.boundary_path = boundary_path
        self.boundaries: list[dict] = []
        self.pulses: set[int] = set()
        self.first: dict[str, int] = {}
        self.losses: Counter[str] = Counter()
        self.received = start
        self.boot: str | None = None
        self.ticks: dict[int, int] = {}
        self.checks = 0
        self.unstable: set[int] = set()
        self.config_unknown: set[int] = set()
        self.epoch: str | None = None
        self.runner_start: dict[str, str] = {}
        self.exit_ns: int | None = None

    def _started(self, pid: int, tick: int, invocation: str) -> None:
        state = _runner_state()
        require(state["InvocationID"] == invocation and state["MainPID"] == state["ExecMainPID"] == str(pid))
        require(state["ActiveState"] == "active" and state["SubState"] == "running")
        natural(int(state["ExecMainStartTimestampMonotonic"]))
        natural(int(state["NRestarts"]), zero=True)
        self.runner_start = state
        assert self.boot is not None
        self.epoch = runner_epoch_digest(self.boot, pid, tick)

    def _exited(self, now: int, *, entered_ns: int | None = None, reap_pending: bool = False) -> None:
        before = self.runner_start
        base = time.monotonic_ns() if entered_ns is None else entered_ns
        slept = False
        state = _runner_state()
        # Allow bounded systemd reap transition (`deactivating` -> `inactive/dead`)
        # only while the original invocation's ExecMain identity stays unchanged.
        for _ in range(15):
            if state.get("ActiveState") not in ("active", "deactivating"):
                break
            if any(
                state.get(key) != before[key]
                for key in ("ExecMainPID", "ExecMainStartTimestampMonotonic", "NRestarts")
            ):
                break
            slept = True
            time.sleep(0.1)
            state = _runner_state()
        elapsed = max(0, time.monotonic_ns() - base) if (slept or reap_pending) else 0
        upper = now + elapsed
        # Some managers clear InvocationID when stopped. Require the same
        # retained ExecMainPID *and* precise start timestamp in every case.
        require(state.get("InvocationID", "") in ("", before["InvocationID"]))
        require(all(state[key] == before[key] for key in
                    ("ExecMainPID", "ExecMainStartTimestampMonotonic", "NRestarts")))
        require(state["ActiveState"] == "inactive" and state["SubState"] == "dead" and state["MainPID"] == "0")
        require(state["Restart"] == "no" and state["Result"] == "success")
        require(state["ExecMainCode"] == "1" and state["ExecMainStatus"] == "0")
        exited = natural(int(state["ExecMainExitTimestampMonotonic"])) * 1000
        require(self.start <= exited <= upper and self.exit_ns in (None, exited))
        self.exit_ns = exited
        if slept or reap_pending:
            self.received = max(self.received, upper)

    def check(self, now: int, path: Path, invocation: str) -> bool:
        entered_ns = time.monotonic_ns()
        if now < self.received:
            self.errors["collector_clock"] += 1
            return False
        self.received = now
        boot = _boot_domain()
        if self.boot is not None and self.boot != boot:
            self.errors["clock_domain_changed"] += 1
            return False
        self.boot = boot
        for pid, label in self.labels.items():
            try:
                try:
                    tick = _start_ticks(pid)
                except FileNotFoundError as exc:
                    if label != UNITS[0] or not self.runner_start:
                        raise
                    self._exited(now, entered_ns=entered_ns, reap_pending=isinstance(exc, ProcessExited))
                    continue
                if label == UNITS[0]:
                    require(self.exit_ns is None, "runner_reappeared")
                    if not self.checks:
                        self._started(pid, tick, invocation)
                if self.ticks.setdefault(pid, tick) != tick:
                    self.unstable.add(self.source_map[label])
            except (OSError, LookupError, ValueError):
                self.unstable.add(self.source_map[label])
            if not self.checks:
                readable, target = _proc_env_value(pid, "ALEPH_E4_SOCKET")
                if not readable or target != str(path):
                    self.config_unknown.add(self.source_map[label])
                if self.boundary_path is not None:
                    readable, target = _proc_env_value(pid, "ALEPH_E4_BOUNDARY_SOCKET")
                    if not readable or target != str(self.boundary_path):
                        self.config_unknown.add(self.source_map[label])
        self.checks += 1
        if self.config_unknown:
            self.errors["socket_config_unverified"] = len(self.config_unknown)
        if self.unstable:
            self.errors["producer_changed_or_exited"] = len(self.unstable)
            return False
        return True

    def accept(self, pid: int, frame: bytes, now: int) -> None:
        if now < self.received:
            self.errors["collector_clock"] += 1
            return
        self.received = now
        old = len(self.rows) + len(self.receipts)
        label = self.labels.get(pid)
        previous = self.last.get(label, (0, 0))[0] if label is not None else 0
        super().accept(pid, frame, now)
        # At most one accepted receipt per accepted attempt. Malformed or
        # unattributed payloads contribute errors, never arbitrary bytes.
        if label is None or len(self.rows) + len(self.receipts) == old:
            return
        seq = self.last[label][0]
        self.first.setdefault(label, seq)
        if seq > previous + 1:
            self.losses[label] += seq - previous - 1
        self.frames.append(dict(source=self.source_map[label], received_ns=now, frame_hex=frame.hex()))

    def receive_boundary(self, listener: socket.socket) -> None:
        raw, control, flags, _ = listener.recvmsg(BOUNDARY.size, socket.CMSG_SPACE(wire.CRED.size))
        received = time.monotonic_ns()
        pids = [wire.CRED.unpack(data)[0] for level, kind, data in control
                if level == socket.SOL_SOCKET and kind == vars(socket)["SCM_CREDENTIALS"]
                and len(data) == wire.CRED.size]
        if (flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC) or len(pids) != 1 or pids[0] not in self.labels
                or len(raw) != BOUNDARY.size):
            self.errors["invalid_boundary_sender"] += 1
            return
        magic, phase, ns, _, _, _ = BOUNDARY.unpack(raw)
        if magic != b"AE45" or phase not in (1, 2) or ns > received or received < self.received:
            self.errors["invalid_boundary"] += 1
            return
        if ns < self.start:
            return  # The auxiliary socket can bind before AE41. Never use a pre-listening baseline.
        if len(self.boundaries) >= MAX_BOUNDARIES:
            self.errors["boundary_overflow"] += 1
            return
        source = self.source_map[self.labels[pids[0]]]
        self.received = received
        self.pulses.add(source)
        self.boundaries.append(dict(source=source, received_ns=received, frame_hex=raw.hex()))

    def progress(self, now: int) -> dict:
        return dict(
            status="INCOMPLETE_EVIDENCE", live_authorized=False, elapsed_ms=(now - self.start) // 1_000_000,
            sources=len(self.labels), silent_sources=len(self.labels) - len(self.last),
            attempts=len(self.rows), receipts=len(self.receipts), missing_sequences=sum(self.losses.values()),
            unresolved_histories=len(self.histories) - len(self.receipts), transport_errors=sum(self.errors.values()),
            unverified_tails=len(self.labels),
            boundary_frames=len(self.boundaries), boundary_sources=len(self.pulses),
        )

    def archive(self, finish: int) -> dict:
        errors = self.errors.copy()
        if self.checks < 2 or self.boot is None:
            errors["incomplete_identity_checks"] += 1
        if self.exit_ns is None or self.epoch is None:
            errors["runner_exit_unverified"] += 1
        elif self.last.get(UNITS[0], (0, 0))[1] // 1000 > self.exit_ns // 1000:
            errors["runner_attempt_after_exit"] += 1
        if finish < self.received:
            errors["collector_clock"] += 1
        if finish - self.start < wire.WINDOW:
            errors["short_window"] += 1
        if len(self.receipts) < len(self.histories):
            errors["missing_history_receipt"] += len(self.histories) - len(self.receipts)
        sources = list(self.source_map.values())
        states = []
        for label, source in self.source_map.items():
            last, ns = self.last.get(label, (None, None))
            states.append(dict(source=source, first_seq=self.first.get(label), last_seq=last,
                               last_attempt_ns=ns, missing_sequences=self.losses[label], silent=last is None,
                               process_unstable=source in self.unstable,
                               config_unverified=source in self.config_unknown))
        record = dict(
            schema=SCHEMA, status="INCOMPLETE_EVIDENCE", live_authorized=False, source_map=self.source_map,
            window=dict(sources=sources, start_ns=self.start, end_ns=finish, frames=self.frames,
                        errors=sum(errors.values()) + len(sources)),
            diagnostics=dict(clock="CLOCK_MONOTONIC", boot_domain=self.boot, identity_checks=self.checks,
                             runner_epoch_digest=self.epoch, runner_exit_ns=self.exit_ns,
                             sources=states, errors=dict(errors), unverified_tails=len(sources),
                             overflow_requested=self.overflow_requested, kernel_drops=self.kernel_drops),
        )
        if self.boundary_path is not None:
            for pid, label in self.labels.items():
                if self.boot is not None and pid in self.ticks:
                    key = runner_epoch_digest(self.boot, pid, self.ticks[pid])
                    states[self.source_map[label]]["epoch_digest"] = key
            return dict(record, schema=SCHEMA_V2, boundaries=self.boundaries)
        return record


def reaudit_window(record: dict, *, faults: list, lifecycle_proofs: dict) -> dict:
    """Attach externally witnessed outcomes. Sequence agreement cannot establish provenance."""
    require(record["schema"] == SCHEMA and isinstance(faults, list) and isinstance(lifecycle_proofs, dict))
    labels = record["source_map"]
    require(labels == _sources(list(labels)), "invalid_roster")
    window, diag = record["window"], record["diagnostics"]
    sources = list(range(len(labels)))
    require(window["sources"] == sources and diag["unverified_tails"] == len(sources))
    errors = sum(natural(n, zero=True) for n in diag["errors"].values())
    require(window["errors"] == errors + len(sources), "invalid_error_count")
    require(diag["clock"] == "CLOCK_MONOTONIC" and diag["boot_domain"] and natural(diag["identity_checks"]) >= 2,
            "missing_boundary")
    require(diag.get("runner_epoch_digest") and diag.get("runner_exit_ns") is not None, "runner_exit_unverified")
    require(len(window["frames"]) <= 2 * MAX_ATTEMPTS, "archive_size")
    replayed, _ = _window(dict(window, faults=faults, errors=errors))
    proofs = {str(k): v for k, v in lifecycle_proofs.items() if type(k) in (int, str)}
    require(len(proofs) == len(lifecycle_proofs) and set(proofs) == {str(s) for s in sources}, "lifecycle_roster")
    require(len(diag["sources"]) == len(sources))
    for source, state in zip(sources, diag["sources"], strict=True):
        proof = proofs[str(source)]
        require(state["source"] == source and isinstance(proof, dict))
        natural(proof.get("producer_epoch"))
        require(natural(proof.get("start_seq")) == 1 and proof.get("clean_exit_verified") is True, "missing_boundary")
        end = natural(proof.get("end_seq"), zero=True)
        require(proof.get("idle_confirmed") is (end == 0), "idle_unverified")
        require(state["first_seq"] == (1 if end else None) and state["last_seq"] == (end or None), "tail_mismatch")
        require(replayed.last.get(str(source), (0, 0))[0] == end, "tail_mismatch")
    return dict(window, faults=faults, errors=errors)


def _open_private(output: Path) -> int:
    require(output.is_absolute() and output.parent.resolve() == output.parent, "unsafe_directory")
    parent = os.open(output.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        info = os.fstat(parent)
        require(info.st_uid == os.geteuid() and not info.st_mode & 0o077, "unsafe_directory")
        return os.open(output.name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=parent)
    finally:
        os.close(parent)


@contextmanager
def _boundary_socket(path: Path) -> Iterator[socket.socket]:
    require(path.is_absolute() and path.parent.resolve() == path.parent)
    directory = path.parent.stat()
    require(directory.st_uid == os.geteuid() and not directory.st_mode & 0o027, "unsafe_directory")
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as listener:
        listener.setsockopt(socket.SOL_SOCKET, vars(socket)["SO_PASSCRED"], 1)
        listener.bind(str(path))
        identity = path.lstat()
        try:
            path.chmod(0o600)
            wire._align_socket_group(path, identity, directory.st_gid)
            path.chmod(0o620)
            yield listener
        finally:
            try:
                current = path.lstat()
                if stat.S_ISSOCK(current.st_mode) and os.path.samestat(current, identity):
                    path.unlink()
            except FileNotFoundError:
                pass


def collect_private(path: Path, seconds: int, output: Path, *, progress_seconds: int = 0,
                    boundary_path: Path | None = None) -> dict:
    require(path != output and 1 <= natural(seconds) <= 3600 and 0 <= natural(progress_seconds, zero=True) <= 3600)
    require(path.is_absolute() and path.parent.resolve() == path.parent)
    # Check before reserving a file. bind() is still exclusive if another
    # receiver wins the race. Never probe, replace, or unlink a prior socket.
    require(boundary_path not in (path, output))
    if os.path.lexists(path) or (boundary_path is not None and os.path.lexists(boundary_path)):
        raise FileExistsError("socket_occupied")
    recorder: Recorder | None = None
    next_progress = 0

    def start(names: dict, at: int) -> Recorder:
        nonlocal recorder
        recorder = Recorder(names, at, boundary_path=boundary_path)
        return recorder

    def read_boundary(listener: socket.socket) -> None:
        assert recorder is not None
        recorder.receive_boundary(listener)

    def checkpoint(now: int, roster: dict) -> str:
        nonlocal next_progress
        assert recorder is not None
        ok = recorder.check(now, path, roster[UNITS[0]][2])
        if progress_seconds and now >= next_progress:
            print(canonical(recorder.progress(now)), file=sys.stderr, flush=True)
            next_progress = now + progress_seconds * 1_000_000_000
        if not ok:
            return "failed"
        return "exited" if recorder.exit_ns is not None else "active"

    boundary = _boundary_socket(boundary_path) if boundary_path else nullcontext()
    with os.fdopen(_open_private(output), "wb") as handle, boundary as listener:
        try:
            if listener is None:
                observed, finish = wire.collect(path, seconds, observer=start, checkpoint=checkpoint)
            else:
                observed, finish = wire.collect(path, seconds, observer=start, checkpoint=checkpoint,
                                                auxiliary=(listener, read_boundary))
            require(observed is recorder)
        except (OSError, ValueError, LookupError, subprocess.SubprocessError, KeyboardInterrupt):
            if recorder is None:
                raise
            recorder.errors["collection_interrupted"] += 1
            finish = time.monotonic_ns()
        assert recorder is not None
        record = recorder.archive(finish)
        content = (canonical(record) + "\n").encode()
        require(len(content) <= MAX_BYTES * (2 if boundary_path else 1), "archive_size")
        info = os.fstat(handle.fileno())
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and stat.S_IMODE(info.st_mode) == 0o600)
        handle.write(content)
        handle.flush()
        os.fsync(handle.fileno())
    return dict(recorder.progress(finish), transport_errors=sum(record["diagnostics"]["errors"].values()))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True, type=Path)
    parser.add_argument("--boundary-socket", type=Path)
    parser.add_argument("--seconds", type=int, required=True)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--progress-seconds", type=int, default=0)
    args = parser.parse_args()
    try:
        result = collect_private(args.socket, args.seconds, args.output, progress_seconds=args.progress_seconds,
                                 boundary_path=args.boundary_socket)
        print(canonical(result))
        return 0
    except (LookupError, OSError, ValueError, subprocess.SubprocessError, KeyboardInterrupt) as exc:
        print(canonical(dict(status="INCOMPLETE_EVIDENCE", error=type(exc).__name__, live_authorized=False)))
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
