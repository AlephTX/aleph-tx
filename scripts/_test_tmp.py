#!/usr/bin/env python3
"""Shared executable-safe temporary directory helper for Python unit tests."""

from __future__ import annotations

import os
from pathlib import Path
from tempfile import TemporaryDirectory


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
            return TemporaryDirectory(dir=local_cache)
    except OSError:
        pass
    return TemporaryDirectory()
