"""Stop the processes recorded by the local Make launcher, strategy first."""

import calendar
import errno
import fcntl
import os
import signal
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path


def process_identity(pid: int) -> tuple[str, str] | None:
    result = subprocess.run(
        ["ps", "-ww", "-p", str(pid), "-o", "lstart=", "-o", "stat=", "-o", "comm="],
        env={**os.environ, "LC_ALL": "C", "TZ": "UTC"}, capture_output=True, text=True, check=False,
    )
    if result.returncode == 1 and not result.stdout.strip() and not result.stderr.strip():
        return None
    result.check_returncode()
    *started, state, command = result.stdout.strip().split(maxsplit=6)
    if state.startswith("Z"):
        return None
    if sys.platform.startswith("linux"):
        try:
            command = os.readlink(f"/proc/{pid}/exe")
        except FileNotFoundError:
            return None
    return Path(command).name, " ".join(started)


def started_after_record(start: str, record: Path) -> bool:
    started_at = calendar.timegm(time.strptime(start, "%a %b %d %H:%M:%S %Y"))
    return started_at > record.stat().st_mtime


@dataclass(frozen=True)
class LocalProcess:
    record: Path
    pid: int
    identity: tuple[str, str]

    @classmethod
    def from_record(cls, record: Path, executable: str) -> "LocalProcess":
        raw = record.read_text().strip()
        if not raw.isascii() or not raw.isdecimal() or int(raw) <= 1:
            raise ValueError(f"Invalid PID in {record}")
        pid = int(raw)
        identity = process_identity(pid)
        if identity is None or identity[0] != executable:
            raise ValueError(f"PID in {record} cannot be verified as {executable}")
        owner = record.with_suffix(".owner")
        stamp = owner.read_text().splitlines() if owner.exists() else []
        if stamp and stamp != [raw, identity[1]]:
            raise ValueError(f"Launch identity in {record} no longer matches its owner")
        # Legacy PID files are written after launch. A newer process with the
        # same executable and a recycled PID belongs to a different launch.
        if started_after_record(identity[1], record):
            raise ValueError(f"PID in {record} was reused after the record was written")
        return cls(record, pid, identity)

    def running(self) -> bool:
        current = process_identity(self.pid)
        if current is not None and current != self.identity:
            raise RuntimeError(f"Process identity changed for {self.record}")
        return current is not None

    def signal_and_wait(self, sig: signal.Signals, seconds: float) -> bool:
        open_pid = getattr(os, "pidfd_open", None)
        send_pid = getattr(signal, "pidfd_send_signal", None)
        fd = None
        try:
            if open_pid and send_pid:
                try:
                    fd = open_pid(self.pid)
                except OSError as error:
                    if error.errno != errno.ENOSYS:
                        raise
            if self.running():
                if fd is not None and send_pid:
                    send_pid(fd, sig)
                else:
                    os.kill(self.pid, sig)
        except ProcessLookupError:
            return True
        finally:
            if fd is not None:
                os.close(fd)
        deadline = time.monotonic() + seconds
        # During exit, ps can report a different command for the same process.
        # Wait for its original PID generation to disappear before removing its record.
        while (current := process_identity(self.pid)) is not None and current[1] == self.identity[1]:
            if time.monotonic() >= deadline:
                return False
            time.sleep(0.2)
        return True

    def remove_record(self) -> None:
        try:
            owner = self.record.with_suffix(".owner")
            if owner.exists():
                with owner.open("r+") as handle:
                    try:
                        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    except BlockingIOError:
                        return
                    stamp = handle.read().splitlines()
                    if (not stamp or stamp == [str(self.pid), self.identity[1]]) and (
                        self.record.read_text().strip() == str(self.pid)
                    ):
                        handle.seek(0)
                        handle.truncate()
                        handle.flush()
                        self.record.unlink()
            elif self.record.read_text().strip() == str(self.pid):
                self.record.unlink()
        except FileNotFoundError:
            pass


def stop_local_exchange(pid_dir: Path, exchange: str, feeder_bin: Path) -> None:
    prefix = f"{exchange}-"
    strategies = [
        LocalProcess.from_record(record, record.stem[len(prefix):])
        for record in sorted(pid_dir.glob(f"{prefix}*.pid"))
    ]
    if not strategies:
        raise ValueError("Strategy PID record missing. Cannot verify a local strategy stop.")
    feeder_record = pid_dir / f"feeder-{exchange}.pid"
    feeder = LocalProcess.from_record(feeder_record, feeder_bin.name) if feeder_record.exists() else None
    for strategy in strategies:
        if not strategy.signal_and_wait(signal.SIGINT, 30):
            raise RuntimeError(f"Strategy still running for {strategy.record}. Feeder left running.")
        strategy.remove_record()
    if feeder:
        if not feeder.signal_and_wait(signal.SIGTERM, 10) and not feeder.signal_and_wait(signal.SIGKILL, 2):
            raise RuntimeError(f"Feeder still running for {feeder.record}")
        feeder.remove_record()
    print("Recorded local processes exited. Verify exchange orders and positions separately.")


def print_status(pid_dir: Path, feeder_bin: Path) -> None:
    for record in sorted(pid_dir.glob("*.pid")):
        prefix, _, strategy = record.stem.partition("-")
        try:
            proc = LocalProcess.from_record(record, feeder_bin.name if prefix == "feeder" else strategy)
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
            print(f"{record.stem}: stopped or unverified")
        else:
            print(f"{record.stem}: running (PID {proc.pid})")


if __name__ == "__main__":
    try:
        if sys.argv[1] == "--status":
            print_status(Path(sys.argv[2]), Path(sys.argv[3]))
        else:
            stop_local_exchange(Path(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
