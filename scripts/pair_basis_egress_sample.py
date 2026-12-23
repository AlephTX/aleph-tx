"""Read-only Linux service egress sample. No socket addresses, PIDs or account rows leave the host."""

import json
import re
import subprocess
import time
from collections import Counter, deque
from http.client import HTTPConnection, HTTPException
from pathlib import Path

UNITS = ("aleph-tx-pair-basis", "aleph-tx-feeder", "aleph-tx-monitor",
         "aleph-perp-capture-rwa", "aleph-perp-capture-crypto", "aleph-perp-capture-bulk")
MONITOR_SOURCES = ("Hyperliquid", "TradeXYZ", "Entropy", "Arcus")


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


def members(roster):
    result = {}
    for unit, (cg, main, _) in roster.items():
        ids = {int(line) for line in (Path("/sys/fs/cgroup") / cg[1:] / "cgroup.procs").read_text().splitlines()}
        if main not in ids:
            raise ValueError("missing main process")
        result[(cg, main)] = unit
        for i, child in enumerate(sorted(ids - {main}), 1):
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
    return dict(schema="pair_basis_egress_sample_v1", elapsed_s=round(last - start, 3), samples=count,
                largest_gap_s=round(max_gap, 3), stable_roster=stable, unmatched_rows=unowned,
                socket_disappearances=churn, counter_resets=gaps, unique_sockets=len(seen),
                monitor_stamp_changes=dict(completion), missing_monitor_polls=misses,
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
