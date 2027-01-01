"""Bounded, offline filename inventory. No file payloads, identifiers or evidence credit."""

from __future__ import annotations

import argparse
import json
import os
import re
import stat
import unicodedata
from collections import Counter, defaultdict
from contextlib import contextmanager
from pathlib import Path
from typing import Any

_CASES = {"normal", "lost_receipt", "rate_limit", "timeout", "partial_fill"}
_RECEIVER = {"meter", "orders", "journal", "http", "witness"}
_SENDER = {"timing", "faults"}
_PART = re.compile(r"([A-Za-z0-9_-]{1,96})\.(meter|orders|journal|http|witness|timing|faults)\.json")
_QUEUE = {"plan.json", "dispatch.jsonl", "orders.jsonl", "fills.jsonl", "market.jsonl"}
_NODE = ("node_order_statuses", "node_order_statuses_by_block")
_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_NONBLOCK


def _excluded(name):
    folded = unicodedata.normalize("NFKC", name).casefold()
    compact = re.sub(r"[^a-z0-9]", "", folded)
    return (
        any(
            s in compact
            for s in (
                "w41",
                "w42",
                "w43",
                "sealed",
                "holdout",
                "auth",
                "credential",
                "privatekey",
                "apikey",
                "secret",
                "password",
            )
        )
        or folded in {".git", ".ssh", ".aws", ".gnupg", ".config", ".kube"}
        or folded.startswith(".env")
        or folded.endswith((".pem", ".key", ".p12"))
    )


@contextmanager
def _directory(parts, parent=None):
    # Pin every ancestor. An lstat or resolve check on the last path alone is insufficient.
    fd = os.open(parts[0], _FLAGS, dir_fd=parent)
    try:
        for part in parts[1:]:
            child = os.open(part, _FLAGS, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


def _hint(name):
    """Untrusted name patterns, never proof of venue, stream or completeness."""
    normalized = re.sub(r"[^a-z0-9]", "", name.casefold())
    for token, kind in (
        ("nodeorderstatusesbyblock", _NODE[1]),
        ("nodeorderstatuses", _NODE[0]),
        ("historicalorders", "historical_orders"),
        ("orderstatus", "order_status"),
        ("orderupdates", "order_updates"),
        ("userfills", "user_fills"),
        ("upstreamclock", "upstream_clock"),
        ("supervisorclock", "supervisor_clock"),
        ("fragment", "fragment"),
    ):
        if token in normalized:
            return kind
    # Joining name segments would turn a suffix such as "abc.lock" into a clock.
    if "clock" in name.casefold():
        return "clock"
    return None


def _file(name, files, groups, queue):
    match = _PART.fullmatch(name)
    if match:
        trial, part = match.groups()
        groups[trial].add(part)
        files[part] += 1
    elif name in {"capture.json", "e4-index.json", "rate_limit.passive.json"}:
        files[name] += 1
    elif name in _QUEUE:
        files[name] += 1
        queue.add(name)
    elif name in {"receipt.json", "assignment.json", "queue-receipt.json"}:
        files["possible_queue_receipt_or_assignment"] += 1
    elif name.endswith(".unsigned.json"):
        files["unsigned"] += 1
    elif name.endswith(".journal.jsonl"):
        files["runner_journal"] += 1
    elif name.endswith((".part", ".tmp", ".partial")):
        files["fragment"] += 1
    else:
        files[_hint(name) or "other"] += 1


def _summarize(groups, queue, layouts):
    # Never join tokens across directories, even if spelling or device matches.
    if queue == _QUEUE:
        layouts["queue_sets"] += 1
    for trial, parts in groups.items():
        prefix = "case" if trial in _CASES else "trial"
        if parts == _RECEIVER | _SENDER:
            category = "combined"
        elif parts == _RECEIVER:
            category = "receiver"
        elif parts == _SENDER:
            category = "supervisor"
        else:
            category = "fragment"
        layouts[prefix + "_" + category] += 1


def inventory(roots, *, max_depth=6, max_nodes=20000):
    """Inspect explicit absolute roots. Depth zero lists only the roots' direct entries."""
    report: dict[str, Any] = dict(
        schema="pair_basis_e4_inventory_v1",
        status="INVALID_ROOTS",
        e4_credit=False,
        provenance_verified=False,
        live_authorized=False,
    )
    if not (
        type(max_depth) is int
        and 0 <= max_depth <= 32
        and type(max_nodes) is int
        and 1 <= max_nodes <= 200_000
        and isinstance(roots, (list, tuple))
        and 1 <= len(roots) <= 64
    ):
        return report
    paths = []
    for raw in roots:
        if not isinstance(raw, (str, Path)) or "\0" in str(raw):
            return report
        path = Path(raw)
        if (
            path.anchor != "/"
            or not 2 <= len(path.parts) <= 128
            or ".." in path.parts
            or any(_excluded(part) for part in path.parts)
            or any(path == p or p in path.parents or path in p.parents for p in paths)
        ):
            return report
        paths.append(path)

    files, directories, layouts, skipped, errors = (Counter() for _ in range(5))
    nodes = 0
    seen = set()

    def walk(parts, parent, depth):
        nonlocal nodes
        try:
            with _directory(parts, parent) as fd:
                info = os.fstat(fd)
                key = info.st_dev, info.st_ino
                if key in seen:
                    skipped["repeat_directory"] += 1
                    return
                seen.add(key)
                directories[_hint(parts[-1]) or "other"] += 1
                groups, queue = defaultdict(set), set()
                with os.scandir(fd) as entries:
                    for entry in entries:
                        if nodes >= max_nodes:
                            skipped["node_limit"] = 1
                            break
                        nodes += 1
                        if _excluded(entry.name):
                            skipped["excluded"] += 1
                            continue
                        try:
                            st = entry.stat(follow_symlinks=False)
                        except OSError:
                            errors["stat"] += 1
                            continue
                        if stat.S_ISDIR(st.st_mode):
                            if depth >= max_depth:
                                skipped["depth_limit"] += 1
                            else:
                                walk((entry.name,), fd, depth + 1)
                        elif stat.S_ISREG(st.st_mode):
                            _file(entry.name, files, groups, queue)
                        elif stat.S_ISLNK(st.st_mode):
                            skipped["symlink"] += 1
                        else:
                            skipped["special"] += 1
                _summarize(groups, queue, layouts)
                if os.fstat(fd).st_mtime_ns != info.st_mtime_ns:
                    errors["directory_changed"] += 1
        except FileNotFoundError:
            errors["missing"] += 1
        except PermissionError:
            errors["permission"] += 1
        except OSError:
            errors["directory"] += 1

    for root in paths:
        if nodes >= max_nodes:
            skipped["node_limit"] = 1
            break
        nodes += 1
        walk(root.parts, None, 0)
    partial = errors or skipped["depth_limit"] or skipped["node_limit"] or skipped["repeat_directory"]
    report.update(
        status="PARTIAL" if partial else "METADATA_ONLY",
        nodes=nodes,
        files=dict(files),
        directories=dict(directories),
        layouts=dict(layouts),
        skipped=dict(skipped),
        errors=dict(errors),
    )
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__, exit_on_error=False, allow_abbrev=False)
    parser.add_argument("--root", action="append")
    parser.add_argument("--max-depth", type=int, default=6)
    parser.add_argument("--max-nodes", type=int, default=20000)
    try:
        args, extra = parser.parse_known_args()
        result = inventory(None if extra else args.root, max_depth=args.max_depth, max_nodes=args.max_nodes)
    except argparse.ArgumentError:
        result = inventory(None)
    print(json.dumps(result, sort_keys=True))
    return {"METADATA_ONLY": 0, "PARTIAL": 1, "INVALID_ROOTS": 2}[result["status"]]


if __name__ == "__main__":
    raise SystemExit(main())
