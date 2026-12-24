"""Read-only Linux service egress sample. No socket addresses, PIDs or account rows leave the host."""

import json
import os
import re
import stat
import subprocess
import time
from collections import Counter, deque
from http.client import HTTPConnection, HTTPException
from pathlib import Path

UNITS = ("aleph-tx-pair-basis", "aleph-tx-feeder", "aleph-tx-monitor",
         "aleph-perp-capture-rwa", "aleph-perp-capture-crypto", "aleph-perp-capture-bulk")
SPREAD_FUNDING_UNITS = ("aleph-perp-capture-rwa", "aleph-perp-capture-crypto")
MONITOR_SOURCES = ("Hyperliquid", "TradeXYZ", "Entropy", "Arcus")
_MONITOR_READ_PROBE_EXES = frozenset({
    "/usr/bin/systemctl",
    "/bin/systemctl",
    "/usr/bin/journalctl",
    "/bin/journalctl",
    "/usr/bin/chronyc",
})
_SAFE_SERVICE_UNIT_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.@-]*\.service$")
_SAFE_SYSTEMCTL_PROP_RE = re.compile(r"^[A-Za-z0-9_,]+$")


def _read_proc_environ_bytes(pid: int, *, proc_root: Path = Path("/proc")) -> bytes | None:
    """Read raw `/proc/<pid>/environ` bytes, using `sudo -n cat` only on Linux `PermissionError`."""
    if isinstance(pid, bool) or not isinstance(pid, int) or pid <= 0:
        return None
    env_path = proc_root / str(pid) / "environ"
    try:
        return env_path.read_bytes()
    except PermissionError:
        if proc_root != Path("/proc"):
            return None
        try:
            proc = subprocess.run(
                ["sudo", "-n", "cat", "--", f"/proc/{pid}/environ"],
                check=True,
                timeout=2,
                capture_output=True,
            )
            return proc.stdout
        except (OSError, subprocess.SubprocessError):
            return None
    except OSError:
        return None


def _proc_env_value(pid: int, key: str, *, proc_root: Path = Path("/proc")) -> tuple[bool, str | None]:
    """Read a single non-secret env var from `/proc/<pid>/environ`. Never exposes other keys."""
    raw = _read_proc_environ_bytes(pid, proc_root=proc_root)
    # Empty environ on a live systemd-managed process indicates a zombie/exit race; fail closed as unverified.
    if not raw:
        return False, None
    prefix = (key + "=").encode("ascii")
    for entry in raw.split(b"\x00"):
        if entry.startswith(prefix):
            return True, entry[len(prefix):].decode("utf-8", errors="replace")
    return True, None


def _proc_state(pid: int, *, proc_root: Path = Path("/proc")) -> str | None:
    try:
        stat_raw = (proc_root / str(pid) / "stat").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    rparen = stat_raw.rfind(")")
    if rparen == -1:
        return None
    fields = stat_raw[rparen + 1:].split()
    return fields[0] if fields else None


def _classify_capture_child(pid: int, *, proc_root: Path = Path("/proc")) -> str:
    """Classify a cgroup child PID as `perp_capture`, `other`, or `unverified` (fail-closed)."""
    state = _proc_state(pid, proc_root=proc_root)
    if state is None:
        return "unverified"
    if state in ("Z", "X", "x"):
        return "other"
    inspected = False
    try:
        comm = (proc_root / str(pid) / "comm").read_text(encoding="utf-8", errors="replace").strip()
        inspected = True
        if comm == "perp-capture":
            return "perp_capture"
    except OSError:
        pass
    try:
        argv = (proc_root / str(pid) / "cmdline").read_bytes().split(b"\x00")
        inspected = True
        if argv and Path(argv[0].decode("utf-8", errors="replace")).name == "perp-capture":
            return "perp_capture"
    except OSError:
        pass
    return "other" if inspected else "unverified"


def capture_spread_funding_status(
    roster: dict,
    names: dict | None = None,
    *,
    proc_root: Path = Path("/proc"),
) -> dict[str, list[str]]:
    """Verify live `rwa`/`crypto` capture supervisors and at least one live `perp-capture` child
    each have `ALEPH_SPREAD_FUNDING_HISTORY=1` loaded (detecting un-restarted parent env drift)."""
    inactive: set[str] = set()
    unverified: set[str] = set()
    for unit in SPREAD_FUNDING_UNITS:
        if unit not in roster or names is None:
            unverified.add(unit)
            continue
        cg, main_pid, _ = roster[unit]
        capture_children: list[int] = []
        unit_unverified = False
        for (proc_cg, pid), label in names.items():
            if proc_cg == cg and pid != main_pid and label.startswith(unit + "/"):
                kind = _classify_capture_child(pid, proc_root=proc_root)
                if kind == "perp_capture":
                    capture_children.append(pid)
                elif kind == "unverified":
                    unit_unverified = True
        if not capture_children:
            unit_unverified = True
        for pid in (main_pid, *capture_children):
            readable, value = _proc_env_value(pid, "ALEPH_SPREAD_FUNDING_HISTORY", proc_root=proc_root)
            if not readable:
                unit_unverified = True
            elif value != "1":
                inactive.add(unit)
                break
        if unit not in inactive and unit_unverified:
            unverified.add(unit)
    return {"inactive": sorted(inactive), "unverified": sorted(unverified)}


def command(*args):
    return subprocess.run(args, check=True, text=True, timeout=5, capture_output=True).stdout


def check_runner_stopped():
    raw = command("systemctl", "show", "-p", "ActiveState,SubState,MainPID,Result,Restart",
                  "aleph-tx-pair-basis.service")
    fields = dict(r.split("=", 1) for r in raw.splitlines() if "=" in r)
    if fields != dict(ActiveState="inactive", SubState="dead", MainPID="0", Result="success", Restart="no"):
        raise ValueError("runner not cleanly stopped")


def inventory(*, maintenance=False):
    if maintenance:
        check_runner_stopped()
    units = tuple(u for u in UNITS if not maintenance or u != "aleph-tx-pair-basis")
    services = command("systemctl", "list-units", "--no-legend", "--plain", "--type=service",
                       "--state=running", "aleph*.service")
    known = {u + ".service" for u in units}
    if {r.split()[0] for r in services.splitlines() if r.strip()} != known:
        raise ValueError("service set changed")
    roster = {}
    for unit in units:
        raw = command("systemctl", "show", "-p", "ControlGroup,MainPID,InvocationID", unit + ".service")
        values = dict(r.split("=", 1) for r in raw.splitlines() if "=" in r)
        cg = values["ControlGroup"]
        if not cg.startswith("/") or ".." in cg or not cg.endswith("/" + unit + ".service"):
            raise ValueError("unexpected control group")
        if not re.fullmatch("[a-f0-9]{32}", values["InvocationID"]) or int(values["MainPID"]) <= 0:
            raise ValueError("missing service identity")
        roster[unit] = (cg, int(values["MainPID"]), values["InvocationID"])
    return roster


def _read_proc_exe_identity(
    pid: int,
    *,
    proc_root: Path = Path("/proc"),
) -> tuple[str, tuple[int, int]] | None:
    """Resolve `/proc/<pid>/exe` target path and `(st_dev, st_ino)` identity, using
    `sudo -n readlink`/`stat` only on Linux `PermissionError` under `/proc`."""
    exe_path = proc_root / str(pid) / "exe"
    try:
        target = os.readlink(exe_path)
        exe_stat = os.stat(exe_path)
        return target, (exe_stat.st_dev, exe_stat.st_ino)
    except PermissionError:
        if proc_root != Path("/proc"):
            return None
        try:
            link_proc = subprocess.run(
                ["sudo", "-n", "readlink", "--", f"/proc/{pid}/exe"],
                check=True,
                timeout=2,
                capture_output=True,
                text=True,
            )
            stat_proc = subprocess.run(
                ["sudo", "-n", "stat", "-L", "-c", "%d %i", "--", f"/proc/{pid}/exe"],
                check=True,
                timeout=2,
                capture_output=True,
                text=True,
            )
            target = link_proc.stdout.rstrip("\n")
            dev_s, ino_s = stat_proc.stdout.strip().split()
            return target, (int(dev_s), int(ino_s))
        except (OSError, subprocess.SubprocessError, ValueError):
            return None
    except OSError:
        return None


def _parse_proc_cmdline(raw: bytes) -> list[str] | None:
    if not raw:
        return None
    trimmed = raw[:-1] if raw.endswith(b"\x00") else raw
    parts = trimmed.split(b"\x00")
    if not parts or any(not p for p in parts):
        return None
    try:
        return [p.decode("utf-8") for p in parts]
    except UnicodeDecodeError:
        return None


def _is_allowed_monitor_probe_argv(exe_name: str, argv: list[str]) -> bool:
    if not argv or Path(argv[0]).name != exe_name:
        return False
    if exe_name == "chronyc":
        return argv[1:] == ["tracking"]
    if exe_name == "systemctl":
        if len(argv) < 3 or argv[1] != "show":
            return False
        saw_no_pager = False
        i = 2
        while i < len(argv):
            arg = argv[i]
            if arg == "--no-pager":
                saw_no_pager = True
                i += 1
            elif arg.startswith("--property="):
                if not _SAFE_SYSTEMCTL_PROP_RE.fullmatch(arg[len("--property="):]):
                    return False
                i += 1
            elif arg == "-p":
                if i + 1 >= len(argv) or not _SAFE_SYSTEMCTL_PROP_RE.fullmatch(argv[i + 1]):
                    return False
                i += 2
            elif _SAFE_SERVICE_UNIT_RE.fullmatch(arg):
                i += 1
            else:
                return False
        return saw_no_pager
    if exe_name == "journalctl":
        if len(argv) < 2:
            return False
        saw_no_pager = False
        i = 1
        while i < len(argv):
            arg = argv[i]
            if arg == "--no-pager":
                saw_no_pager = True
                i += 1
            elif arg == "-u":
                if i + 1 >= len(argv) or not _SAFE_SERVICE_UNIT_RE.fullmatch(argv[i + 1]):
                    return False
                i += 2
            elif arg == "-n":
                if i + 1 >= len(argv) or not (argv[i + 1].isascii() and argv[i + 1].isdigit()):
                    return False
                i += 2
            elif arg == "-o":
                if i + 1 >= len(argv) or argv[i + 1] not in ("json", "cat"):
                    return False
                i += 2
            else:
                return False
        return saw_no_pager
    return False


def _is_monitor_read_probe(
    pid: int,
    *,
    proc_root: Path = Path("/proc"),
    allowed_exes: frozenset[str] = _MONITOR_READ_PROBE_EXES,
    require_root_owner: bool = True,
) -> bool:
    """Return True iff `pid` is a verified read-only `systemctl show`, `journalctl`,
    or `chronyc tracking` probe spawned transiently inside `aleph-tx-monitor.service`.
    Any OSError, vanished PID, inode mismatch, mutating/network flag, writable target,
    or unexpected executable fails closed (returns False)."""
    if isinstance(pid, bool) or not isinstance(pid, int) or pid <= 0:
        return False
    exe_identity = _read_proc_exe_identity(pid, proc_root=proc_root)
    if exe_identity is None:
        return False
    target, exe_dev_ino = exe_identity
    if target not in allowed_exes:
        return False
    try:
        info = os.stat(target)
        raw_cmd = (proc_root / str(pid) / "cmdline").read_bytes()
    except OSError:
        return False
    if (info.st_dev, info.st_ino) != exe_dev_ino:
        return False
    if not stat.S_ISREG(info.st_mode) or (info.st_mode & 0o022):
        return False
    if require_root_owner and info.st_uid != 0:
        return False
    argv = _parse_proc_cmdline(raw_cmd)
    return argv is not None and _is_allowed_monitor_probe_argv(Path(target).name, argv)


def members(
    roster,
    *,
    proc_root: Path = Path("/proc"),
    cgroup_root: Path = Path("/sys/fs/cgroup"),
):
    result = {}
    for unit, (cg, main, _) in roster.items():
        ids = {int(line) for line in (cgroup_root / cg[1:] / "cgroup.procs").read_text().splitlines()}
        if main not in ids:
            raise ValueError("missing main process")
        result[(cg, main)] = unit
        children = []
        for child in sorted(ids - {main}):
            if unit == "aleph-tx-monitor" and _is_monitor_read_probe(child, proc_root=proc_root):
                continue
            children.append(child)
        for i, child in enumerate(children, 1):
            result[(cg, child)] = f"{unit}/child-{i}"
    return result


def counters(raw, names):
    observed = {}
    unknown = 0
    for line in raw.splitlines():
        if not line.strip():
            continue
        group = re.search(r"\bcgroup:(\S+)", line)
        owners = set(re.findall(r"\bpid=(\d+)", line))
        cookie = re.search(r"\bsk:([0-9a-fA-F]+)\b", line)
        sent = re.search(r"\bbytes_sent:(\d+)", line)
        if not group or len(owners) != 1 or not cookie or not sent:
            unknown += 1
            continue
        label = names.get((group[1], int(owners.pop())))
        if label is None:
            unknown += 1
            continue
        key = label, cookie[1]
        if key in observed:
            raise ValueError("duplicate socket counter")
        observed[key] = int(sent[1])
    return observed, unknown


def monitor_stamps():
    # The loopback endpoint returns cached snapshots. Never emit response bodies.
    client = HTTPConnection("127.0.0.1", 8765, timeout=4)
    try:
        client.request("GET", "/api/status")
        response = client.getresponse()
        if response.status != 200:
            return {}
        data = json.loads(response.read(4 * 1024 * 1024))["accounts"]
        return {k: (v["as_of"], v["state"]) for k, v in data.items()
                if k in MONITOR_SOURCES and v.get("as_of") and v.get("state") in ("error", "ready")}
    finally:
        client.close()


def sample(seconds=120, interval=2) -> dict:
    if not 1 <= interval <= seconds <= 3600:
        raise ValueError("invalid sampling interval")
    roster = inventory()
    names = members(roster)
    previous = {}
    tx = Counter()
    samples = Counter()
    peak = Counter()
    rolling = Counter()
    peak_bytes = Counter()
    frames = deque()
    seen = set()
    unowned = churn = gaps = misses = 0
    completion = Counter()
    stale = {}
    start = time.monotonic()
    last = start
    max_gap = 0.0
    count = seconds // interval + 1
    for index in range(count):
        time.sleep(max(0, start + index * interval - time.monotonic()))
        if members(roster) != names:
            raise ValueError("process roster changed")
        raw = command("sudo", "-n", "ss", "-HntOiep", "--cgroup", "state", "established", "( dport = :443 )")
        current, unknown = counters(raw, names)
        now = time.monotonic()
        if index:
            max_gap = max(max_gap, now - last)
        last = now
        unowned += unknown
        opened = Counter(name for name, _ in current)
        for name, active in opened.items():
            samples[name] += 1
            peak[name] = max(peak[name], active)
        if index:
            churn += len(previous.keys() - current.keys())
        delta = Counter()
        for key, value in current.items():
            # First observations have no known in-window baseline.
            if key in previous:
                if value >= previous[key]:
                    delta[key[0]] += value - previous[key]
                else:
                    gaps += 1
            seen.add(key)
        # Deltas are timestamped at observation. This is a sampled byte peak,
        # never a quota estimate or a bound on activity between observations.
        tx.update(delta)
        frames.append((now, delta))
        rolling.update(delta)
        while frames[0][0] <= now - 60:
            rolling.subtract(frames.popleft()[1])
        peak_bytes |= rolling
        previous = current
        if index % 5 == 0:
            try:
                stamps = monitor_stamps()
            except (OSError, HTTPException, ValueError, KeyError, TypeError, AttributeError):
                stamps = {}
            if set(stamps) != set(MONITOR_SOURCES):
                misses += 1
            for venue, (stamp, state) in stamps.items():
                if venue in stale and stamp != stale[venue]:
                    bucket = "arcus" if venue == "Arcus" else "hl"
                    completion[f"{bucket}_{state}"] += 1
                stale[venue] = stamp
    stable = inventory() == roster and members(roster) == names
    spread = (
        capture_spread_funding_status(roster, names)
        if stable
        else {"inactive": [], "unverified": sorted(SPREAD_FUNDING_UNITS)}
    )
    return dict(schema="pair_basis_egress_sample_v1", elapsed_s=round(last - start, 3), samples=count,
                largest_gap_s=round(max_gap, 3), stable_roster=stable, unmatched_rows=unowned,
                socket_disappearances=churn, counter_resets=gaps, unique_sockets=len(seen),
                monitor_stamp_changes=dict(completion), missing_monitor_polls=misses,
                spread_funding_inactive=spread["inactive"],
                spread_funding_unverified=spread["unverified"],
                sampled_peak_bytes_60s={name: peak_bytes[name] for name in names.values()},
                processes={name: [samples[name], peak[name], tx[name]] for name in names.values()},
                shared_ip_complete=False, live_authorized=False)


def failure(exc):
    categories = ("service set changed", "unexpected control group", "missing service identity",
                  "missing main process", "process roster changed", "duplicate socket counter")
    return dict(incomplete=True, error=type(exc).__name__,
                reason=str(exc) if str(exc) in categories else "sample failed", live_authorized=False)


if __name__ == "__main__":
    try:
        print("SAFE", json.dumps(sample(), sort_keys=True))
    except Exception as exc:
        print("SAFE", json.dumps(failure(exc)))
        raise SystemExit(1) from None
