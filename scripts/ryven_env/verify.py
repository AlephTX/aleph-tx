"""Offline-only reproducibility check for the specific, pre-window coordinator rehearsal.

The unregistered shutdown caller in this exact diagnostic tree has an abort guard.
It cannot authorize a strategy verdict or the use of any production runtime.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import re
import subprocess
import sys
import tarfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
STATE = ROOT / ".agent-state"
READY = STATE / "ryven_readiness_20261227"
REFERENCE = READY / "rust/final"
FROZEN = STATE / "ryven_forward_20261227/frozen"
PLAN = "37f5d6de49a07de0776d4bbd55cd777f9efe8eb3a03e2d8bbc20858e4c1ff575"
BUILD = "61ffed98d27d0534748439ce5d129d9bcab3a23462bc8e51c4dafef1edc16c00"
SUMMARIES = {
    "probe": "e6a2493a06a3ff3aaf51ee0f4b5ad35566470f097be7a839f0f074554e8a0dc4",
    "pulse": "0bc1c19751793a6c9d4d984905b5c32b2e38ec0230a883d89a8ac95eb83e0a1b",
    "dev": "71cacdeae87b4d8162582c90dc97f13e093691070c9ae7c52f18d0c527a611d8",
    "synthetic": "5e554311d4a5ecfd5eb35f37770ad84eba23e74921f17e81c9989a9c389ef9a9",
}
SOURCES = {
    "probe": READY / "rehearsal",
    "pulse": READY / "pulse_input",
    "dev": STATE / "ryven_replay_20261226/inputs/20261224",
}
CALLER = "src/runtime/pair_basis_portfolio_shutdown.rs"
REVIEW = STATE / "reviews/20261227-2230-shutdown-fence"
CANDIDATES = {
    "earlier": (
        REVIEW / "before" / Path(CALLER).name,
        "db46ed020bbc88ff31a54d5c46aab87dd6ec263d53c15587790988bc2a3743f4",
    ),
    "later": (REVIEW / "check-guard" / CALLER, "c02e8c223287fe3acf5bb2b9377acfb3d978ec32651967a90a134a91867752c9"),
}
CARGO = ("cargo", "test", "--offline", "--locked", "-p", "aleph-tx", "--lib")
CASES = ("visible", "zero")


def require(ok: object) -> None:
    if not ok:
        raise ValueError("invalid local evidence")


def digest(obj: dict) -> str:
    return hashlib.sha256(json.dumps(obj, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()).hexdigest()


def sha(f: Path) -> str:
    require(f.is_file() and not f.is_symlink())
    with f.open("rb") as data:
        return hashlib.file_digest(data, "sha256").hexdigest()


def store(f: Path, obj) -> None:
    with f.open("x") as data:
        json.dump(obj, data, sort_keys=True, allow_nan=False)
        data.write("\n")


def read(f: Path) -> dict:
    obj = json.loads(f.read_bytes())
    require(type(obj) is dict)
    return obj


def source_index() -> dict:
    require(sha(REFERENCE / "build.json") == BUILD)
    build = read(REFERENCE / "build.json")
    plan, source = read(FROZEN / "plan.json"), read(FROZEN / "source.json")
    require(digest(plan) == PLAN == build["registration_digest"] and plan["code_digest"] == digest(source))
    require(build["scorable"] is False and build["live_authorized"] is False)
    files = build["build_inputs"]
    require(len(source) == 62 and len(files) == 708 and CALLER not in source)
    for name, expected in source.items():
        require(sha(FROZEN / "source" / name) == expected)
        if not name.startswith("scripts/"):
            require(files[name] == expected)
    for path, expected in CANDIDATES.values():
        require(sha(path) == expected)
    old = CANDIDATES["later"][0].read_bytes()
    guarded = (REFERENCE / "project" / CALLER).read_bytes()
    call = b"budget.observe_initial_leg(v, cancel, acct);"
    failure = b'let _ = (v, cancel, acct); panic!("live shutdown unavailable in offline replay");'
    require(old.count(call) == 1 and guarded == old.replace(call, failure))
    return files


def check_tree(project: Path, files: dict) -> None:
    require(project.is_dir() and not project.is_symlink())
    paths = list(project.rglob("*"))
    require(not any(f.is_symlink() for f in paths))
    require(set(files) == {str(f.relative_to(project)) for f in paths if not f.is_dir()})
    for name, expected in files.items():
        f = project / name
        require(f.resolve().is_relative_to(project.resolve()) and sha(f) == expected)


def environment(dest: Path) -> dict:
    env = {k: os.environ[k] for k in ("HOME", "TMPDIR", "PATH", "CARGO_HOME", "RUSTUP_HOME") if k in os.environ}
    return dict(
        env,
        CARGO_TARGET_DIR=str(dest / "build"),
        CARGO_NET_OFFLINE="true",
        CARGO_PROFILE_TEST_DEBUG="0",
        ALEPH_BUILD_GIT_COMMIT="isolated-rehearsal",
    )


def launch(cmd, project: Path, env: dict, log: Path) -> int:
    with log.open("xb") as f:
        return subprocess.run(
            cmd, cwd=project, env=env, stdout=f, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, check=False
        ).returncode


def executable(dest: Path) -> Path:
    raw = (dest / "compile.log").read_text()
    require("7 passed; 0 failed; 2 ignored;" in raw)
    (name,) = re.findall(r"Running unittests src/lib.rs \((.*)\)", raw)
    file = (dest / "source" / name).resolve()
    require(
        re.fullmatch(
            r"(?:deps/aleph_tx-[a-f0-9]{16}|build/aleph-tx/([a-f0-9]{16})/out/aleph_tx-\1)",
            str(file.relative_to(dest / "build/debug")),
        )
    )
    require(file.is_file())
    return file


def reference(group: str) -> dict:
    path = REFERENCE / group / "summary.json"
    require(sha(path) == SUMMARIES[group])
    obj = read(path)
    require(obj["build_digest"] == BUILD)
    if group in SOURCES:
        folder = SOURCES[group]
        for name, h in obj["inputs"].items():
            f = folder / name
            require(f.resolve().is_relative_to(folder.resolve()) and sha(f) == h)
    for case in CASES:
        require(sha(REFERENCE / group / (case + ".json")) == obj["results"][case]["sha256"])
    if group in ("probe", "pulse"):
        folder = SOURCES[group]
        report = read(REFERENCE / group / "visible.json")
        require(sha(folder / "projection.json") == report["projection_sha256"])
        for name, h in read(folder / "projection.json")["files"].items():
            f = folder / name
            require(f.resolve().is_relative_to(folder.resolve()) and sha(f) == h)
        w = read(folder / "window.json")
        require(w == {"start_ms": report["start_ms"], "end_ms": report["cutoff_ms"]})
    return obj


def replay(dest: Path, group: str) -> None:
    record = reference(group)
    folder = dest / group
    folder.mkdir()
    entry = "rehearsal::cross_midnight"
    env = dict(environment(dest), RYVEN_OUTPUT=str(folder))
    if group in SOURCES:
        entry = "public_inputs"
        env.update(RYVEN_INPUT=str(SOURCES[group]), RYVEN_MODE="dev" if group == "dev" else "probe")
    cmd = [str(executable(dest)), "--ignored", "--exact", "ryven_readiness::" + entry]
    require(launch(cmd, dest / "source", env, folder / "test.log") == 0)
    require(record == reference(group))
    for case in CASES:
        require(sha(folder / (case + ".json")) == record["results"][case]["sha256"])


def all_replays(dest: Path) -> None:
    check_tree(dest / "source", source_index())
    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        list(pool.map(lambda group: replay(dest, group), ("dev", "synthetic", "probe", "pulse")))


def cargo_manifest(dest: Path) -> dict:
    src = dest / "source"

    def run(*args: str):
        return (
            subprocess.run(
                args, cwd=src, env=environment(dest), stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True
            )
            .stdout.decode()
            .strip()
        )

    rust = run("rustc", "-vV")
    (target,) = re.findall(r"^host: ([a-zA-Z0-9_-]+)$", rust, re.M)
    require(target == "aarch64-apple-darwin" and rust.splitlines()[0] == read(REFERENCE / "executable.json")["rustc"])
    obj = json.loads(
        run("cargo", "metadata", "--offline", "--locked", "--format-version=1", "--filter-platform", target)
    )
    packages = tomllib.loads((src / "Cargo.lock").read_text())["package"]
    indexed = {(v["name"], v["version"], v.get("source")): v.get("checksum") for v in packages}
    external = {}
    local = {}
    rows = 0
    for package in obj["packages"]:
        name, ver, origin = (package[k] for k in ("name", "version", "source"))
        locked = indexed[name, ver, origin]
        path = Path(package["manifest_path"]).parent
        if origin is None:
            require(path.resolve().is_relative_to(src))
            local[name] = sha(path / "Cargo.toml")
            continue
        require(origin == "registry+https://github.com/rust-lang/crates.io-index")
        instance = f"{name}-{ver}"
        require(path.name == instance and path.parents[1].name == "src" and path.parents[2].name == "registry")
        archive = path.parents[2] / "cache" / path.parent.name / (instance + ".crate")
        require(sha(archive) == locked)
        members = {}
        with tarfile.open(archive, "r:gz") as tf:
            for item in tf:
                if item.isdir():
                    continue
                require(item.isfile() and item.name.startswith(instance + "/"))
                rel = item.name[len(instance) + 1 :]
                target_file = path / rel
                require(rel not in members and target_file.resolve().is_relative_to(path))
                raw = tf.extractfile(item)
                if raw is None:
                    raise ValueError("missing file payload")
                h = hashlib.sha256(raw.read()).hexdigest()
                require(h == sha(target_file))
                members[rel] = h
        extra = {str(f.relative_to(path)) for f in path.rglob("*") if not f.is_dir()} - set(members)
        require(extra <= {".cargo-ok"})
        external[instance] = dict(lock_checksum=locked, unpacked_digest=digest(members), files=len(members))
        rows += len(members)
    tools = {}
    for binary in ("rustc", "cargo"):
        f = Path(run("rustup", "which", binary))
        with f.open("rb") as stream:
            tools[binary] = hashlib.file_digest(stream, "sha256").hexdigest()
    return dict(
        rustc=rust,
        cargo=run("cargo", "-Vv"),
        clang=run("clang", "--version").splitlines()[0],
        sdk=run("xcrun", "--show-sdk-version"),
        tools=tools,
        host=target,
        lock_count=len(indexed),
        resolved_count=len(obj["packages"]),
        external_count=len(external),
        verified_unpacked_files=rows,
        external=external,
        local=local,
        feature_tree=hashlib.sha256(
            run(
                "cargo",
                "tree",
                "--offline",
                "--locked",
                "-p",
                "aleph-tx",
                "--target",
                target,
                "--prefix",
                "depth",
                "--edges",
                "features",
                "--format",
                "{p} {f}",
            )
            .replace(str(src), "_")
            .encode()
        ).hexdigest(),
    )


def emit_source(dest: Path, label=None) -> Path:
    files = source_index()
    project = dest / (label or "source")
    project.mkdir(mode=0o700)
    for name, expected in files.items():
        src = REFERENCE / "project" / name
        if label and name == CALLER:
            src, expected = CANDIDATES[label]
            files[name] = expected
        target = project / name
        target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        require(sha(src) == expected)
        with target.open("xb") as stream:
            stream.write(src.read_bytes())
    check_tree(project, files)
    return project


def negative(dest: Path) -> dict:
    summary = {}
    for label, (_, expected) in CANDIDATES.items():
        source = emit_source(dest, label)
        log = dest / (label + ".log")
        code = launch(
            ("cargo", "check", "--offline", "--locked", "-p", "aleph-tx", "--lib"), source, environment(dest), log
        )
        require(code != 0)
        txt = log.read_text()
        errors = sorted(set(re.findall(r"error\[(E\d+)\]", txt)))
        symbol = "verify_single_after_shutdown" if label == "earlier" else "observe_initial_leg"
        require(errors and symbol in txt)
        summary[label] = dict(caller=expected, errors=errors, missing=symbol, status=code, log_digest=sha(log))
    return summary


def history() -> list[dict]:
    """Only inspect tracked variants of the documented public module."""

    def git(*args):
        return subprocess.run(["git", *args], cwd=ROOT, check=True, capture_output=True).stdout

    inventory = git("rev-list", "--objects", "--all", "--", CALLER).splitlines()
    hashes = {row.split()[0].decode() for row in inventory if row.endswith((" " + CALLER).encode())}
    found = []
    for blob in sorted(hashes):
        raw = git("cat-file", "blob", blob)
        found.append(
            {
                "blob": blob,
                "observed": b"fn shutdown_and_verify_portfolio_observed" in raw,
                "single": b"fn verify_single_after_shutdown" in raw,
                "budget_call": b"observe_initial_leg(" in raw,
            }
        )
    return found


def report(dest: Path, binary: str) -> dict:
    index = source_index()
    check_tree(dest / "source", index)
    log = (dest / "compile.log").read_text()
    require("7 passed; 0 failed; 2 ignored;" in log)
    require(re.fullmatch("[a-f0-9]{64}", binary))
    executable_hash = read(REFERENCE / "executable.json")["sha256"]
    require(sha(REFERENCE / "executable.json") == "2bec0b81e7db29ac228f9ca20e5e4961560edf370089c5933b91d835f66e7aab")
    incompat = read(dest / "incompatibility.json")
    require(set(incompat) == set(CANDIDATES))
    for label, (_, expected) in CANDIDATES.items():
        check_tree(dest / label, {**index, CALLER: expected})
        row = incompat[label]
        log_path = dest / (label + ".log")
        required_error = {"earlier": "E0432", "later": "E0599"}[label]
        require(row["status"] != 0 and sha(log_path) == row["log_digest"] and row["caller"] == expected)
        require(required_error in row["errors"] and f"error[{required_error}]" in log_path.read_text())
    result = {}
    for group in SUMMARIES:
        baseline = reference(group)
        run = dest / group
        require("1 passed; 0 failed;" in (run / "test.log").read_text())
        bound = {}
        for case in CASES:
            path = run / (case + ".json")
            require(sha(path) == baseline["results"][case]["sha256"])
            data = read(path)
            require(data["live_authorized"] is False and data["scorable"] is False and data["verified_net"] is None)
            if group in ("probe", "pulse"):
                require(data["projection_sha256"] == sha(SOURCES[group] / "projection.json"))
            bound[case] = {"digest": sha(path), "arms": baseline["results"][case]["arms"]}
        result[group] = dict(outputs=bound, runlog=sha(run / "test.log"))
    local = read(dest / "toolchain.json")
    require(local["external_count"] == len(local["external"]) == 251 and local["resolved_count"] == 256)
    return dict(
        registration=PLAN,
        build_manifest=BUILD,
        frozen=62,
        copied_files=len(index),
        distinct_paths=16,
        build_log=sha(dest / "compile.log"),
        binary_sha256=binary,
        identical_binary=binary == executable_hash,
        toolchain_manifest=sha(dest / "toolchain.json"),
        target_registry_crates=local["external_count"],
        registry_files=local["verified_unpacked_files"],
        host=local["host"],
        commit_override="isolated-rehearsal",
        offline_tests=7,
        identical_simulated_outputs=result,
        source_variants=json.loads((dest / "history.json").read_bytes()),
        dependency_incompatibility=incompat,
        abort_guard=True,
        original_runtime_complete=False,
        independent_attestation=None,
        actual_account_costs=None,
        status="INCOMPLETE_EVIDENCE",
        live_authorized=False,
        scorable=False,
        verifier_sha256=sha(Path(__file__)),
    )


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    choices = p.add_mutually_exclusive_group(required=True)
    choices.add_argument("--rebuild", type=Path)
    choices.add_argument("--verify", type=Path)
    a = p.parse_args()
    dest = (a.verify or a.rebuild).resolve()
    require(dest.parent == (STATE / "ryven_acceptance_20261227").resolve() and dest.name.startswith("freeze"))
    if a.rebuild:
        dest.mkdir(mode=0o700)
        project = emit_source(dest)
        store(dest / "history.json", history())
        require(not (dest / "build").exists())
        store(dest / "toolchain.json", cargo_manifest(dest))
        require(launch([*CARGO, "ryven_readiness"], project, environment(dest), dest / "compile.log") == 0)
        exe = executable(dest)
        binary = sha(exe)
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            future = pool.submit(all_replays, dest)
            store(dest / "incompatibility.json", negative(dest))
            future.result()
        require(sha(exe) == binary)
        require(read(dest / "toolchain.json") == cargo_manifest(dest))
        store(dest / "report.json", report(dest, binary))
    saved = read(dest / "report.json")
    require(saved == report(dest, saved["binary_sha256"]))
    if (dest / "build").exists():
        require(sha(executable(dest)) == saved["binary_sha256"])
    print(
        json.dumps(
            dict(
                archive_verified=True,
                replay_paths=saved["distinct_paths"],
                binary_archived=executable(dest).exists() if (dest / "build").exists() else False,
                live_authorized=False,
                scorable=False,
            ),
            sort_keys=True,
        )
    )


if __name__ == "__main__":
    os.umask(0o077)
    try:
        main()
    except Exception:
        print("invalid_or_incomplete_offline_environment", file=sys.stderr)
        raise SystemExit(1) from None
