#!/usr/bin/env python3
"""Export frozen Tokyo RWA windows as `arcus_rh_turnover --replay` JSONL tapes.

Each tape covers one window and one Arcus x Lighter-RH symbol. It contains the
same causal event stream the Method 2 research benchmark replays: Arcus BBO
changes, Lighter-RH BBO changes (both with a <= 1 s heartbeat) and Arcus public
trades, keyed on `available_at_ms` and clipped to the overlap of both books.
Next to each tape the exporter writes a replay profile derived from the canary
example with the symbol, inferred tick, warm-up, terminal drain and
`declared_end_ms` (window start + 10 h) set, and a manifest with SHA-256 hashes
so two binaries can be compared on byte-identical inputs.

The exporter only reads the lakehouse. `-w28` campaigns are never discovered
or read. `duckdb` is imported lazily, so the module stays stdlib-only at import
time.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
from pathlib import Path
import subprocess
import sys
from typing import Any, Iterable, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
PARENT_SCRIPTS = SCRIPT_DIR.parent
for _p in (PARENT_SCRIPTS, SCRIPT_DIR):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

import research_arcus_rh_maker_hedge_turnover as m2  # noqa: E402

REPO_DIR = SCRIPT_DIR.parents[1]
DEFAULT_BASE_PROFILE = REPO_DIR / "examples" / "arcus_rh_turnover_canary.toml"

_KIND_ARCUS_BOOK = 0
_KIND_HEDGE_BOOK = 1
_KIND_ARCUS_TRADE = 2


def _fmt_float(x: float) -> str:
    """Shortest round-trip repr so the Rust parser sees the exact lakehouse double."""
    if not math.isfinite(x):
        raise ValueError(f"non-finite value in tape: {x!r}")
    return repr(float(x))


def tape_line(row: tuple[int, int, Any, float, float, float]) -> str:
    """Render one merged-stream row as a `TurnoverReplayEvent` JSON line."""
    ts, kind, c2, c3, c4, c5 = row
    if kind == _KIND_ARCUS_BOOK or kind == _KIND_HEDGE_BOOK:
        tag = "arcus_book" if kind == _KIND_ARCUS_BOOK else "hedge_book"
        # Merged-stream book rows are (bid, bid_sz, ask, ask_sz).
        return (
            f'{{"kind":"{tag}","now_ms":{int(ts)},"bid":{_fmt_float(c2)},'
            f'"ask":{_fmt_float(c4)},"bid_sz":{_fmt_float(c3)},"ask_sz":{_fmt_float(c5)}}}'
        )
    if kind == _KIND_ARCUS_TRADE:
        side = str(c2).upper()
        if side not in ("BUY", "SELL"):
            raise ValueError(f"arcus trade without aggressor side at {ts}")
        is_buy = "true" if side == "BUY" else "false"
        return (
            f'{{"kind":"arcus_trade","now_ms":{int(ts)},"price":{_fmt_float(c3)},'
            f'"size":{_fmt_float(c4)},"is_buy_aggressor":{is_buy}}}'
        )
    raise ValueError(f"unknown merged-stream kind {kind!r}")


def _toml_value(v: Any) -> str:
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, float):
        if not math.isfinite(v):
            raise ValueError(f"non-finite TOML value {v!r}")
        return repr(v)
    if isinstance(v, str):
        return json.dumps(v)
    raise TypeError(f"unsupported TOML value {type(v).__name__}")


def load_base_profile(path: Path) -> dict[str, Any]:
    import tomllib

    with path.open("rb") as fh:
        base = tomllib.load(fh)
    nested = [k for k, v in base.items() if isinstance(v, (dict, list))]
    if nested:
        raise ValueError(f"base profile has nested keys the exporter cannot copy: {nested}")
    return base


def render_profile(base: dict[str, Any], overrides: dict[str, Any]) -> str:
    """Flat TOML: base keys in their original order, then any new override keys."""
    merged = dict(base)
    merged.update(overrides)
    if merged.get("dry_run") is not True or merged.get("live_enabled") is not False:
        raise ValueError("replay profiles must keep dry_run = true and live_enabled = false")
    return "".join(f"{k} = {_toml_value(v)}\n" for k, v in merged.items())


def replay_overrides(
    *,
    symbol: str,
    tick_size: float,
    declared_end_ms: int,
    state_dir: str,
) -> dict[str, Any]:
    return {
        "symbol": symbol,
        "arcus_symbol": m2.VENUE_SYMBOL_MAP["arcus"][symbol],
        "lighter_rh_market_id": int(m2.VENUE_SYMBOL_MAP["lighter_robinhood"][symbol]),
        "tick_size": float(tick_size),
        "declared_end_ms": int(declared_end_ms),
        "terminal_drain_ms": int(m2.DEFAULT_TERMINAL_DRAIN_MS),
        "warmup_ms": int(m2.DEFAULT_WARMUP_MS),
        "shm_enabled": False,
        "private_ws_enabled": False,
        "journal_path": f"{state_dir}/replay_journal.ndjson",
        "daily_loss_state_path": f"{state_dir}/replay_daily_loss.json",
    }


def write_tape(path: Path, stream: Iterable[tuple[int, int, Any, float, float, float]]) -> tuple[int, str]:
    """Write a tape and return (event count, SHA-256 of the file bytes)."""
    h = hashlib.sha256()
    n = 0
    with path.open("w", encoding="ascii", newline="\n") as fh:
        for row in stream:
            line = tape_line(row) + "\n"
            fh.write(line)
            h.update(line.encode("ascii"))
            n += 1
    return n, h.hexdigest()


def _sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def export_window(
    con: Any,
    lakehouse: Path,
    camp: dict[str, Any],
    symbols: Sequence[str],
    out_dir: Path,
    base: dict[str, Any],
) -> list[dict[str, Any]]:
    """Export every requested symbol of one campaign. Returns manifest rows."""
    cid = str(camp["campaign_id"])
    if cid.endswith("-w28"):
        raise ValueError("W28 is excluded and must never be exported")
    udate = str(camp["utc_date"])
    arcus_mkts = sorted(m2.VENUE_SYMBOL_MAP["arcus"][s] for s in symbols)
    rh_mkts = sorted(m2.VENUE_SYMBOL_MAP["lighter_robinhood"][s] for s in symbols)
    bbo_arcus = m2._load_venue_bbo_events(
        con, m2.campaign_parquet_files(lakehouse, "bbo_quotes", "arcus", udate, cid), arcus_mkts
    )
    tr_arcus = m2._load_venue_trades_events(
        con, m2.campaign_parquet_files(lakehouse, "public_trades", "arcus", udate, cid), arcus_mkts
    )
    bbo_rh = m2._load_venue_bbo_events(
        con, m2.campaign_parquet_files(lakehouse, "bbo_quotes", "lighter_robinhood", udate, cid), rh_mkts
    )
    rows: list[dict[str, Any]] = []
    for sym in symbols:
        am = m2.VENUE_SYMBOL_MAP["arcus"][sym]
        hm = m2.VENUE_SYMBOL_MAP["lighter_robinhood"][sym]
        row: dict[str, Any] = {
            "window": camp["window"],
            "window_num": camp["window_num"],
            "split": camp["split"],
            "campaign_id": cid,
            "symbol": sym,
        }
        if am not in bbo_arcus or hm not in bbo_rh or am not in tr_arcus:
            row["status"] = "skipped_missing_leg"
            rows.append(row)
            continue
        stream, t0, t1, tick = m2._build_merged_stream(bbo_arcus[am][0], bbo_rh[hm][0], tr_arcus[am])
        if t1 - t0 < m2.DEFAULT_WARMUP_MS + 120_000 or not stream:
            row["status"] = "skipped_short_overlap"
            row["overlap_ms"] = t1 - t0
            rows.append(row)
            continue
        warmup_ms = int(m2.DEFAULT_WARMUP_MS)
        drain_ms = int(m2.DEFAULT_TERMINAL_DRAIN_MS)
        target_span_ms = warmup_ms + m2.TEN_HOURS_MS + drain_ms
        declared_end_ms = min(t1, t0 + target_span_ms)
        active_quoting_ms = max(0, declared_end_ms - t0 - warmup_ms - drain_ms)
        covers_full_10h_active = active_quoting_ms >= m2.TEN_HOURS_MS
        status = "exported" if covers_full_10h_active else "exported_diagnostic_short"
        stem = f"{camp['window']}_{sym}"
        tape_path = out_dir / f"{stem}.jsonl"
        profile_path = out_dir / f"{stem}.toml"
        n_events, tape_sha = write_tape(tape_path, stream)
        profile = render_profile(
            base,
            replay_overrides(
                symbol=sym,
                tick_size=tick,
                declared_end_ms=declared_end_ms,
                state_dir=str(out_dir / "state"),
            ),
        )
        profile_path.write_text(profile, encoding="utf-8")
        row.update(
            {
                "status": status,
                "tape": tape_path.name,
                "profile": profile_path.name,
                "events": n_events,
                "start_ms": t0,
                "declared_end_ms": declared_end_ms,
                "overlap_end_ms": t1,
                "input_covers_10h": t1 - t0 >= m2.TEN_HOURS_MS,
                "covers_full_10h_active": covers_full_10h_active,
                "warmup_secs": warmup_ms / 1000.0,
                "drain_secs": drain_ms / 1000.0,
                "active_quoting_secs": active_quoting_ms / 1000.0,
                "tick_size": tick,
                "tape_sha256": tape_sha,
                "profile_sha256": _sha256_text(profile),
            }
        )
        rows.append(row)
    return rows


def select_campaigns(
    lakehouse: Path, *, min_window: int, max_window: int, windows: Sequence[int] | None
) -> list[dict[str, Any]]:
    camps = m2.discover_w01_w27_campaigns(lakehouse, "rwa", min_window=min_window, max_window=max_window)
    if windows:
        wanted = set(windows)
        camps = [c for c in camps if int(c["window_num"]) in wanted]
    return [c for c in camps if not str(c["campaign_id"]).endswith("-w28")]


def run_export(args: argparse.Namespace) -> int:
    symbols = list(args.symbols or m2.RWA_ARCUS_RH_SYMBOLS)
    unknown = [s for s in symbols if s not in m2.RWA_ARCUS_RH_SYMBOLS]
    if unknown:
        raise SystemExit(f"symbols without an Arcus x Lighter-RH pair: {unknown}")
    if 28 in (args.windows or []):
        raise SystemExit("W28 is excluded and must never be exported")
    out_dir: Path = args.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "state").mkdir(exist_ok=True)
    base = load_base_profile(args.base_profile)
    camps = select_campaigns(
        args.lakehouse, min_window=args.min_window, max_window=args.max_window, windows=args.windows
    )
    import duckdb  # lazy: keep the module importable without it

    con = duckdb.connect(":memory:")
    con.execute(f"SET preserve_insertion_order=false; SET threads={int(args.threads)};")
    rows: list[dict[str, Any]] = []
    for camp in camps:
        rows.extend(export_window(con, args.lakehouse, camp, symbols, out_dir, base))
        print(
            json.dumps(
                {
                    "window": camp["window"],
                    "exported": sum(r["window"] == camp["window"] and r["status"] == "exported" for r in rows),
                    "diagnostic_short": sum(
                        r["window"] == camp["window"] and r["status"] == "exported_diagnostic_short" for r in rows
                    ),
                }
            ),
            flush=True,
        )
    manifest = {
        "schema": 1,
        "base_profile": str(args.base_profile),
        "base_profile_sha256": hashlib.sha256(args.base_profile.read_bytes()).hexdigest(),
        "excluded_windows": ["w28"],
        "rows": rows,
    }
    (out_dir / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    n_ok = sum(r["status"] == "exported" for r in rows)
    n_short = sum(r["status"] == "exported_diagnostic_short" for r in rows)
    print(
        json.dumps(
            {
                "status": "ok",
                "tapes": n_ok,
                "diagnostic_short": n_short,
                "skipped": len(rows) - n_ok - n_short,
                "manifest": str(out_dir / "manifest.json"),
            }
        )
    )
    return 0


def replay_report_with_stdout(
    binary: Path, profile: Path, tape: Path, strict_through_prob: float
) -> tuple[dict[str, Any], str]:
    proc = subprocess.run(
        [str(binary), "--replay", str(profile), "--tape", str(tape), "--strict-through-prob", repr(strict_through_prob)],
        capture_output=True,
        check=False,
    )
    stdout_sha = hashlib.sha256(proc.stdout).hexdigest()
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()[-2000:]
        return {"_error": err, "_returncode": proc.returncode}, stdout_sha
    return json.loads(proc.stdout.decode("utf-8")), stdout_sha


def replay_report(binary: Path, profile: Path, tape: Path, strict_through_prob: float) -> dict[str, Any]:
    report, _stdout_sha = replay_report_with_stdout(binary, profile, tape, strict_through_prob)
    return report


def _validate_float_atol(float_atol: float) -> float:
    atol = float(float_atol)
    if not math.isfinite(atol) or atol < 0.0:
        raise ValueError(f"float_atol must be finite and >= 0, got {float_atol!r}")
    return atol


def _strict_equal(a: Any, b: Any, *, float_atol: float = 0.0) -> bool:
    """Strict structural equality treating `bool` as distinct from `int`/`float`."""
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a is b
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(_strict_equal(a[k], b[k], float_atol=float_atol) for k in a)
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(_strict_equal(x, y, float_atol=float_atol) for x, y in zip(a, b))
    if a == b:
        return True
    if (
        float_atol > 0.0
        and isinstance(a, (int, float))
        and isinstance(b, (int, float))
        and (isinstance(a, float) or isinstance(b, float))
    ):
        fa, fb = float(a), float(b)
        return math.isfinite(fa) and math.isfinite(fb) and abs(fa - fb) <= float_atol
    return False


def diff_reports(a: dict[str, Any], b: dict[str, Any], *, float_atol: float = 0.0) -> dict[str, Any]:
    """Fields whose values differ, distinguishing missing keys from None and bool from int/float."""
    atol = _validate_float_atol(float_atol)
    out: dict[str, Any] = {}
    for key in sorted(set(a) | set(b)):
        in_a = key in a
        in_b = key in b
        if not in_a or not in_b:
            entry: dict[str, Any] = {"baseline_present": in_a, "candidate_present": in_b}
            if in_a:
                entry["baseline"] = a[key]
            if in_b:
                entry["candidate"] = b[key]
            out[key] = entry
            continue
        va, vb = a[key], b[key]
        if _strict_equal(va, vb, float_atol=atol):
            continue
        entry = {"baseline": va, "candidate": vb}
        if (
            not isinstance(va, bool)
            and not isinstance(vb, bool)
            and isinstance(va, (int, float))
            and isinstance(vb, (int, float))
            and math.isfinite(float(va))
            and math.isfinite(float(vb))
        ):
            entry["abs_delta"] = abs(float(vb) - float(va))
        out[key] = entry
    return out


def _should_compare_row(row: dict[str, Any], *, include_short_diagnostics: bool) -> tuple[bool, bool]:
    """Return (should_run, skipped_as_short_diagnostic) for a manifest row."""
    status = row.get("status")
    if status == "exported":
        is_short = (
            row.get("covers_full_10h_active") is False
            or row.get("input_covers_10h") is False
            or ("active_quoting_secs" in row and float(row["active_quoting_secs"]) < m2.TEN_HOURS_MS / 1000.0)
        )
        if is_short and not include_short_diagnostics:
            return False, True
        return True, False
    if status == "exported_diagnostic_short":
        return (True, False) if include_short_diagnostics else (False, True)
    return False, False


def run_compare(args: argparse.Namespace) -> int:
    tape_dir: Path = args.tape_dir
    manifest = json.loads((tape_dir / "manifest.json").read_text(encoding="utf-8"))
    allow_profile_override = bool(getattr(args, "allow_profile_override", False))
    include_short_diagnostics = bool(getattr(args, "include_short_diagnostics", False))
    try:
        float_atol = _validate_float_atol(getattr(args, "float_atol", 0.0))
    except ValueError as exc:
        raise SystemExit(str(exc)) from exc
    results: list[dict[str, Any]] = []
    skipped_short_diagnostics = 0
    for row in manifest["rows"]:
        should_run, skipped_short = _should_compare_row(
            row, include_short_diagnostics=include_short_diagnostics
        )
        if not should_run:
            if skipped_short:
                skipped_short_diagnostics += 1
            continue
        tape, profile = tape_dir / row["tape"], tape_dir / row["profile"]
        if hashlib.sha256(tape.read_bytes()).hexdigest() != row["tape_sha256"]:
            raise SystemExit(f"tape hash mismatch: {tape.name}")
        expected_profile_sha = row.get("profile_sha256")
        actual_profile_sha = hashlib.sha256(profile.read_bytes()).hexdigest()
        profile_overridden = expected_profile_sha is None or actual_profile_sha != expected_profile_sha
        if profile_overridden and not allow_profile_override:
            raise SystemExit(
                f"profile hash mismatch: {profile.name} "
                f"(expected={expected_profile_sha}, actual={actual_profile_sha})"
            )
        for prob in args.strict_through_prob:
            base, base_stdout_sha = replay_report_with_stdout(args.baseline, profile, tape, prob)
            cand, cand_stdout_sha = replay_report_with_stdout(args.candidate, profile, tape, prob)
            diff = diff_reports(base, cand, float_atol=float_atol)
            stdout_byte_identical = base_stdout_sha == cand_stdout_sha
            res_row: dict[str, Any] = {
                "window": row["window"],
                "symbol": row["symbol"],
                "strict_through_prob": prob,
                "identical": not diff,
                "diff": diff,
                "baseline_stdout_sha256": base_stdout_sha,
                "candidate_stdout_sha256": cand_stdout_sha,
                "stdout_byte_identical": stdout_byte_identical,
                "baseline": base,
                "candidate": cand,
            }
            if allow_profile_override:
                res_row["profile_overridden"] = profile_overridden
                res_row["expected_profile_sha256"] = expected_profile_sha
                res_row["actual_profile_sha256"] = actual_profile_sha
            results.append(res_row)
            print(json.dumps({"window": row["window"], "symbol": row["symbol"], "p": prob, "identical": not diff}), flush=True)
    n_same = sum(r["identical"] for r in results)
    summary = {
        "schema": 1,
        "baseline": str(args.baseline),
        "candidate": str(args.candidate),
        "allow_profile_override": allow_profile_override,
        "include_short_diagnostics": include_short_diagnostics,
        "float_atol": float_atol,
        "skipped_short_diagnostics": skipped_short_diagnostics,
        "runs": len(results),
        "identical": n_same,
        "different": len(results) - n_same,
        "stdout_byte_identical_runs": sum(r["stdout_byte_identical"] for r in results),
        "errors": sum("_error" in r["baseline"] or "_error" in r["candidate"] for r in results),
        "results": results,
    }
    args.output.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps({k: summary[k] for k in ("runs", "identical", "different", "errors")} | {"output": str(args.output)}))
    return 0 if summary["different"] == 0 and summary["errors"] == 0 else 1


def main(argv: Sequence[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)

    ex = sub.add_parser("export", help="write tapes, replay profiles and manifest.json")
    ex.add_argument("--lakehouse", type=Path, default=Path.home() / "aleph-tx-lakehouse")
    ex.add_argument("--out-dir", type=Path, required=True)
    ex.add_argument("--base-profile", type=Path, default=DEFAULT_BASE_PROFILE)
    ex.add_argument("--symbols", nargs="*", default=None)
    ex.add_argument("--windows", nargs="*", type=int, default=None)
    ex.add_argument("--min-window", type=int, default=1)
    ex.add_argument("--max-window", type=int, default=27)
    ex.add_argument("--threads", type=int, default=4)

    cmp_ = sub.add_parser("compare", help="replay every tape through two binaries and diff the reports")
    cmp_.add_argument("--tape-dir", type=Path, required=True)
    cmp_.add_argument("--baseline", type=Path, required=True)
    cmp_.add_argument("--candidate", type=Path, required=True)
    cmp_.add_argument("--strict-through-prob", nargs="+", type=float, default=[0.0])
    cmp_.add_argument("--output", type=Path, required=True)
    cmp_.add_argument(
        "--allow-profile-override",
        action="store_true",
        help="Allow profile SHA-256 mismatch against manifest.json and record expected vs actual hashes.",
    )
    cmp_.add_argument(
        "--include-short-diagnostics",
        action="store_true",
        help="Include exported_diagnostic_short / sub-10h-active windows instead of filtering to full 10h windows.",
    )
    cmp_.add_argument(
        "--float-atol",
        type=float,
        default=0.0,
        help="Absolute tolerance for float comparisons in diff_reports (default: 0.0 exact equality).",
    )

    args = ap.parse_args(argv)
    if args.cmd == "export":
        return run_export(args)
    return run_compare(args)


if __name__ == "__main__":
    raise SystemExit(main())
