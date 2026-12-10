"""Register a foreground Make strategy before replacing this process with it."""

import fcntl
import os
import sys
import tempfile
from pathlib import Path

from scripts.stop_local_exchange import process_identity, started_after_record


def manage_record(record: Path, command: list[str]) -> None:
    record.parent.mkdir(parents=True, exist_ok=True)
    owner_path = record.with_suffix(".owner")
    with owner_path.open("a+") as owner:
        try:
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if command:
                raise RuntimeError(f"A local launch already owns {record}") from None
            return
        if record.exists():
            raw = record.read_text().strip()
            if not raw.isascii() or not raw.isdecimal() or int(raw) <= 1:
                raise ValueError(f"Invalid PID in {record}")
            current = process_identity(int(raw))
            if current is not None and not started_after_record(current[1], record):
                if command:
                    raise RuntimeError(f"Existing process in {record} still needs verification")
                return
            owner.seek(0)
            owner.truncate()
            owner.flush()
            record.unlink()
        if not command:
            return

        pid = os.getpid()
        identity = process_identity(pid)
        if identity is None:
            raise RuntimeError("Could not identify launcher start time")
        owner.seek(0)
        owner.truncate()
        owner.write(f"{pid}\n{identity[1]}\n")
        owner.flush()
        with tempfile.NamedTemporaryFile(mode="w", dir=record.parent, delete=False) as temp:
            temp.write(f"{pid}\n")
        try:
            os.replace(temp.name, record)
            # exec preserves the PID, start time, foreground signals and this lock.
            os.set_inheritable(owner.fileno(), True)
            os.environ["ALEPH_LOCAL_OWNER_FD"] = str(owner.fileno())
            os.execv(command[0], command)
        finally:
            Path(temp.name).unlink(missing_ok=True)
            record.unlink(missing_ok=True)
            owner.seek(0)
            owner.truncate()
            owner.flush()


if __name__ == "__main__":
    try:
        manage_record(Path(sys.argv[1]), sys.argv[2:])
    except (OSError, RuntimeError, ValueError) as error:
        sys.exit(str(error))
