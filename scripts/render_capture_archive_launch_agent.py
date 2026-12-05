#!/usr/bin/env python3
"""Render the Mac LaunchAgent for the existing Tokyo archive operator account."""

import argparse
import os
import plistlib
import shutil
import stat
import sys
from pathlib import Path

LABEL = "com.alephtx.public-capture-archive"


def render(repository: Path, python: Path, path: str, *, from_drive: bool = False) -> bytes:
    ops = repository / ".agent-state" / "forward_ops_20261118"
    wrapper = ops / "tokyo_iap_independent_transport_20261125" / "run-mac.sh"
    archive_job = ops / "standing_capture_archive.py"
    if not archive_job.is_file():
        raise ValueError("the archive script must be installed in this checkout")
    if not python.is_absolute() or not os.access(python, os.X_OK):
        raise ValueError("use an absolute executable Python path")
    arguments = [str(python), "-B", str(archive_job)]
    if from_drive:
        arguments.append("--from-drive")
    else:
        if not os.access(wrapper, os.X_OK) or not shutil.which("gcloud", path=path):
            raise ValueError("the Tokyo IAP wrapper and gcloud must be available")
        arguments.insert(0, str(wrapper))

    logs = ops / ("standing_drive_receive" if from_drive else "standing_public_archive")
    logs.mkdir(mode=0o700, exist_ok=True)
    if logs.is_symlink() or logs.stat().st_uid != os.getuid() or stat.S_IMODE(logs.stat().st_mode) & 0o077:
        raise ValueError("archive job state must be a private directory owned by the operator")
    return plistlib.dumps({
        "Label": LABEL,
        "ProgramArguments": arguments,
        "WorkingDirectory": str(repository),
        "EnvironmentVariables": {"PATH": path, "PYTHONUNBUFFERED": "1"},
        "RunAtLoad": True,
        "StartCalendarInterval": [{"Minute": minute} for minute in (0, 15, 30, 45)],
        "Umask": 0o077,
        "StandardOutPath": str(logs / "launchd.out"),
        "StandardErrorPath": str(logs / "launchd.err"),
    })


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--from-drive", action="store_true", help="Consume Tokyo's Drive readiness markers")
    args = parser.parse_args()
    try:
        payload = render(
            Path(__file__).resolve().parents[1], Path(sys.executable), os.environ["PATH"], from_drive=args.from_drive,
        )
    except (OSError, ValueError) as exc:
        sys.exit(str(exc))
    sys.stdout.buffer.write(payload)
