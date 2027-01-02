#!/usr/bin/env python3
"""Shared executable-safe temporary directory helper for Python unit tests."""

from __future__ import annotations

import os
import re
from pathlib import Path
from tempfile import TemporaryDirectory

_TEMPDIR_SEALED_COLLISION_RE = re.compile(
    r"(?:^|(?<![A-Za-z0-9])|(?<=[a-z])(?=[A-Z]))(?i:w|window[_-]?|win[_-]?)0*4[123](?![0-9])",
)


def non_sealed_tempdir(
    *,
    prefix: str | None = None,
    dir: Path | str | None = None,
) -> TemporaryDirectory[str]:
    """Return a TemporaryDirectory whose random basename never collides with sealed W41-W43 guards."""
    for _ in range(16):
        tmp = TemporaryDirectory(prefix=prefix, dir=dir)
        if not _TEMPDIR_SEALED_COLLISION_RE.search(Path(tmp.name).name):
            return tmp
        tmp.cleanup()
    raise RuntimeError("failed to allocate temporary directory free of sealed W41-W43 token")


def _dir_allows_exec(path: Path) -> bool:
    if not (path.is_dir() and os.access(path, os.W_OK | os.X_OK)):
        return False
    statvfs = getattr(os, "statvfs", None)
    st_noexec = getattr(os, "ST_NOEXEC", None)
    if statvfs is not None and st_noexec is not None:
        try:
            if (statvfs(path).f_flag & st_noexec) != 0:
                return False
        except OSError:
            pass
    return True


def exec_safe_tempdir(base_dir: Path | None = None) -> TemporaryDirectory[str]:
    """Return a TemporaryDirectory backed by an executable filesystem (handles `/tmp` `noexec`)."""
    anchor = Path(__file__).resolve().parent if base_dir is None else Path(base_dir)
    local_cache = anchor / "__pycache__"
    try:
        local_cache.mkdir(parents=True, exist_ok=True)
        if _dir_allows_exec(local_cache):
            return non_sealed_tempdir(dir=local_cache)
    except OSError:
        pass
    return non_sealed_tempdir()
