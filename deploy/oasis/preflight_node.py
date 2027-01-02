#!/usr/bin/env python3
"""Cross-process Oasis node preflight auditor (ARCH-05).

Verifies cross-file Lighter API key-slot uniqueness, cross-runner same-account
STP overlap, `feeder.toml` alignment, POSIX directory writability for
state/ledger paths, systemd `ReadWritePaths` / `ProtectSystem=strict` coverage,
and `dry_run` / `live_enabled` coherence without ever printing private keys,
wallet addresses, or raw `account_index` values.

Stdlib-only (`python3 -E -S -B` safe).
"""

from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import os
import re
import secrets
import shlex
import stat
import sys
import tomllib
from pathlib import Path
from typing import Any, TypeGuard

try:
    import grp
    import pwd
except ImportError:  # pragma: no cover - non-POSIX fallback
    grp = None  # type: ignore[assignment]
    pwd = None  # type: ignore[assignment]

LIGHTER_SLOT_KEYS = (
    "LIGHTER_API_KEY_INDEX",
    "LIGHTER_CANCEL_API_KEY_INDEX",
    "LIGHTER_TAKER_API_KEY_INDEX",
)

EXCH_ID_TO_FEEDER_SECTION: dict[int, str] = {
    1: "hyperliquid",
    2: "lighter",
    3: "edgex",
    4: "01",
    5: "backpack",
    6: "binance",
    7: "arcus",
    8: "lighter_robinhood",
    9: "entropy",
    10: "tradexyz",
    11: "extended",
}

WRITABLE_FILE_KEYS = (
    ("journal_path",),
    ("daily_loss_state_path",),
    ("is_telemetry_path",),
    ("telemetry_path",),
    ("portfolio_cap", "ledger_path"),
)

WRITABLE_DIR_KEYS = (
    ("rh_shared_quota_dir",),
    ("shared_quota_dir",),
    ("nonce_high_water_dir",),
    ("lighter_budget", "shared_quota_dir"),
)

_TOML_ARG_RE = re.compile(r"(/[^\s'\"]+\.toml)\b")
_ENV_ARG_RE = re.compile(r"(/[^\s'\"]+\.env)\b")
_IGNORED_SUFFIXES = (".tmp", ".disabled")


def _redact_account(account_index: str) -> str:
    digest = hashlib.sha256(account_index.encode("utf-8")).hexdigest()[:8]
    return f"sha256:{digest}"


def _is_backup_or_ignored(path: Path) -> bool:
    name = path.name
    if ".bak" in name or name.endswith(_IGNORED_SUFFIXES):
        return True
    return False


def _strip_quotes(value: str) -> str:
    value = value.strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in ('"', "'"):
        return value[1:-1].strip()
    if value and value[0] in ('"', "'"):
        q = value[0]
        end = value.find(q, 1)
        if end != -1:
            return value[1:end].strip()
    if "#" in value:
        value = value.split("#", 1)[0].strip()
    return value


def _parse_dotenv(path: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("export "):
            line = line[len("export ") :].strip()
        if "=" not in line:
            continue
        k, v = line.split("=", 1)
        out[k.strip()] = _strip_quotes(v)
    return out


def _get_nested(cfg: dict[str, Any], path: tuple[str, ...]) -> Any:
    cur: Any = cfg
    for key in path:
        if not isinstance(cur, dict) or key not in cur:
            return None
        cur = cur[key]
    return cur


def _is_subpath(child: Path, parent: Path) -> bool:
    try:
        child.resolve(strict=False).relative_to(parent.resolve(strict=False))
        return True
    except ValueError:
        return False


def check_key_slots(env_files: list[Path]) -> list[dict[str, Any]]:
    """Detect duplicate Lighter API slots and shared HL agent keys across `.env` files."""
    violations: list[dict[str, Any]] = []
    seen_slots: dict[tuple[str, int], tuple[str, str]] = {}
    seen_hl_agents: dict[str, str] = {}
    run_salt = secrets.token_bytes(16)

    for env_path in sorted(env_files):
        if env_path.name == "monitor.env" or _is_backup_or_ignored(env_path):
            continue
        if not env_path.is_file():
            continue
        parsed = _parse_dotenv(env_path)

        hl_key_raw = parsed.get("HYPERLIQUID_AGENT_PRIVATE_KEY", "").strip()
        if hl_key_raw:
            hl_norm = hl_key_raw.lower()
            if hl_norm.startswith("0x"):
                hl_norm = hl_norm[2:]
            hl_digest = hmac.new(run_salt, hl_norm.encode("utf-8"), hashlib.sha256).hexdigest()
            if hl_digest in seen_hl_agents:
                violations.append({
                    "check": "key_slots",
                    "code": "cross_file_hl_agent_collision",
                    "files": [seen_hl_agents[hl_digest], env_path.name],
                    "var": "HYPERLIQUID_AGENT_PRIVATE_KEY",
                    "agent_ref": f"hmac:{hl_digest[:8]}",
                })
            else:
                seen_hl_agents[hl_digest] = env_path.name

        acct_raw = parsed.get("LIGHTER_ACCOUNT_INDEX", "").strip()
        slot_vals = {k: parsed.get(k, "").strip() for k in LIGHTER_SLOT_KEYS if parsed.get(k, "").strip()}
        if not slot_vals:
            continue
        if not acct_raw or not re.fullmatch(r"[0-9]{1,19}", acct_raw):
            violations.append({
                "check": "key_slots",
                "code": "invalid_or_missing_account_index",
                "file": env_path.name,
            })
            continue
        acct_ref = _redact_account(acct_raw)
        intra_seen: dict[int, str] = {}
        for var_name, raw_idx in slot_vals.items():
            if not re.fullmatch(r"[0-9]{1,5}", raw_idx):
                violations.append({
                    "check": "key_slots",
                    "code": "invalid_slot_index",
                    "file": env_path.name,
                    "var": var_name,
                })
                continue
            slot_idx = int(raw_idx)
            if slot_idx in intra_seen:
                violations.append({
                    "check": "key_slots",
                    "code": "duplicate_slot_within_file",
                    "file": env_path.name,
                    "slot": slot_idx,
                    "vars": [intra_seen[slot_idx], var_name],
                    "account_ref": acct_ref,
                })
                continue
            intra_seen[slot_idx] = var_name

            global_key = (acct_raw, slot_idx)
            if global_key in seen_slots:
                prev_file, prev_var = seen_slots[global_key]
                violations.append({
                    "check": "key_slots",
                    "code": "cross_file_slot_collision",
                    "files": [prev_file, env_path.name],
                    "vars": [prev_var, var_name],
                    "slot": slot_idx,
                    "account_ref": acct_ref,
                })
            else:
                seen_slots[global_key] = (env_path.name, var_name)
    return violations


def _join_systemd_continuations(text: str) -> list[str]:
    logical: list[str] = []
    buf: list[str] = []
    for raw in text.splitlines():
        stripped = raw.strip()
        if not buf and (not stripped or stripped.startswith(("#", ";"))):
            continue
        if raw.rstrip().endswith("\\"):
            part = raw.rstrip()[:-1].strip()
            if part:
                buf.append(part)
            continue
        buf.append(stripped)
        logical.append(" ".join(p for p in buf if p))
        buf.clear()
    if buf:
        logical.append(" ".join(p for p in buf if p))
    return logical


_SYSTEMD_LIST_DIRECTIVES = frozenset({
    "CPUAffinity",
    "ConditionPathExists",
    "EnvironmentFile",
    "ExecStartPre",
    "ExecStart",
    "ReadWritePaths",
    "SupplementaryGroups",
    "StateDirectory",
})


def _extract_cli_env_refs(cmd: str) -> list[str]:
    """Extract `.env` paths from an ExecStart/ExecStartPre command preserving CLI order.

    Recognizes explicit `--env <path>`, `--env=<path>`, `--env-optional <path>`,
    `--env-optional=<path>`, and positional `.env` arguments.
    """
    refs: list[str] = []
    try:
        tokens = shlex.split(cmd)
    except ValueError:
        tokens = []
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok in ("--env", "--env-optional") and i + 1 < len(tokens):
            cand = tokens[i + 1].strip()
            if cand and Path(cand).name != "monitor.env":
                refs.append(cand)
            i += 2
            continue
        for prefix in ("--env=", "--env-optional="):
            if tok.startswith(prefix):
                cand = tok[len(prefix) :].strip()
                if cand and Path(cand).name != "monitor.env":
                    refs.append(cand)
                break
        i += 1
    for match in _ENV_ARG_RE.findall(cmd):
        if Path(match).name != "monitor.env" and match not in refs:
            refs.append(match)
    return refs


def parse_systemd_service(path: Path, *, dropins_root: Path | None = None) -> dict[str, Any]:
    """Parse merged `[Unit]`/`[Service]` directives from a unit and `.d/*.conf` drop-ins."""
    unit_attrs: dict[str, list[str]] = {}
    attrs: dict[str, list[str]] = {}
    unit_files = [path]
    dropin_dir = (dropins_root or path.parent) / f"{path.name}.d"
    if dropin_dir.is_dir():
        unit_files.extend(sorted(p for p in dropin_dir.glob("*.conf") if p.is_file()))

    for unit_file in unit_files:
        section = ""
        for line in _join_systemd_continuations(unit_file.read_text(encoding="utf-8")):
            if not line or line.startswith(("#", ";")):
                continue
            if line.startswith("[") and line.endswith("]"):
                section = line[1:-1].strip()
                continue
            if "=" not in line:
                continue
            k, v = line.split("=", 1)
            key, val = k.strip(), v.strip()
            target = unit_attrs if section == "Unit" else (attrs if section == "Service" else None)
            if target is None:
                continue
            if key in _SYSTEMD_LIST_DIRECTIVES and val == "":
                target[key] = []
                continue
            target.setdefault(key, []).append(val)

    cond_paths: list[str] = []
    for raw_cond in unit_attrs.get("ConditionPathExists", []):
        cleaned = raw_cond.lstrip("|").strip()
        if cleaned and not cleaned.startswith("!"):
            cond_paths.append(cleaned)

    exec_pre = attrs.get("ExecStartPre", [])
    exec_main = attrs.get("ExecStart", [])
    toml_refs: list[str] = []
    for cmd in exec_pre + exec_main:
        toml_refs.extend(_TOML_ARG_RE.findall(cmd))

    # Merge env references so ExecStart's CLI order (`--env` / `--env-optional`) takes final
    # precedence over EnvironmentFile and ExecStartPre, matching `pair_basis::collect_env_files`.
    env_refs: list[str] = []
    for env_file in attrs.get("EnvironmentFile", []):
        cleaned = env_file.lstrip("-").strip()
        if cleaned.endswith(".env") and Path(cleaned).name != "monitor.env":
            env_refs.append(cleaned)
    for cmd in exec_pre:
        env_refs.extend(_extract_cli_env_refs(cmd))
    for cmd in exec_main:
        for ref in _extract_cli_env_refs(cmd):
            env_refs = [existing for existing in env_refs if existing != ref]
            env_refs.append(ref)

    rw_paths: list[str] = []
    for entry in attrs.get("ReadWritePaths", []):
        for token in entry.split():
            cleaned = token.lstrip("-+")
            if cleaned:
                rw_paths.append(cleaned)

    supp_groups = [
        g for entry in attrs.get("SupplementaryGroups", []) for g in entry.split() if g
    ]

    raw_wd = attrs.get("WorkingDirectory", [""])[-1].strip()
    wd_clean = _strip_quotes(raw_wd.lstrip("-").strip()) if raw_wd else ""

    cpu_affinity = [tok for entry in attrs.get("CPUAffinity", []) for tok in entry.replace(",", " ").split() if tok]

    return {
        "unit": path.name,
        "condition_paths": cond_paths,
        "user": attrs.get("User", [""])[-1],
        "group": attrs.get("Group", [""])[-1],
        "working_directory": wd_clean,
        "supplementary_groups": supp_groups,
        "protect_system": attrs.get("ProtectSystem", [""])[-1].lower(),
        "state_directories": [x for e in attrs.get("StateDirectory", []) for x in e.split()],
        "read_write_paths": rw_paths,
        "cpu_affinity": cpu_affinity,
        "exec_start_pre": exec_pre,
        "exec_starts": exec_main,
        "toml_refs": list(dict.fromkeys(toml_refs)),
        "env_refs": list(dict.fromkeys(env_refs)),
    }


def _resolve_user_ids(
    username: str, group_name: str = "", extra_groups: list[str] | None = None
) -> tuple[int, set[int]] | None:
    if not username or pwd is None:
        return None
    try:
        pw = pwd.getpwnam(username)
    except KeyError:
        return None
    gids = {pw.pw_gid}
    if grp is not None:
        for gr in grp.getgrall():
            if username in gr.gr_mem:
                gids.add(gr.gr_gid)
        for gname in [group_name, *(extra_groups or [])]:
            if gname:
                try:
                    gids.add(grp.getgrnam(gname).gr_gid)
                except KeyError:
                    pass
    return pw.pw_uid, gids


def _dir_mode_allows(st: os.stat_result, uid_gids: tuple[int, set[int]], required: int) -> bool:
    """Check owner, group or other bits for the service identity, even when auditing as root."""
    uid, gids = uid_gids
    if uid == 0:
        return True
    shift = 6 if st.st_uid == uid else 3 if st.st_gid in gids else 0
    return (st.st_mode >> shift) & required == required


def _can_write_execute_dir(dir_path: Path, uid_gids: tuple[int, set[int]] | None) -> bool:
    st = os.stat(dir_path)
    if not stat.S_ISDIR(st.st_mode):
        return False
    if uid_gids is None:
        return os.access(dir_path, os.W_OK | os.X_OK)
    return _dir_mode_allows(st, uid_gids, os.W_OK | os.X_OK)


def check_mode_coherence(toml_path: Path, cfg: dict[str, Any]) -> list[dict[str, Any]]:
    violations: list[dict[str, Any]] = []
    for scope in (cfg, _as_dict(cfg, "base")):
        if scope.get("dry_run") is True and scope.get("live_enabled") is True:
            violations.append({
                "check": "mode_coherence",
                "code": "contradictory_dry_run_and_live_enabled",
                "file": toml_path.name,
            })
            break
    return violations


def _as_dict(mapping: dict[str, Any], key: str) -> dict[str, Any]:
    val = mapping.get(key)
    return val if isinstance(val, dict) else {}


def check_feeder_alignment(
    toml_path: Path, cfg: dict[str, Any], feeder_cfg: dict[str, Any]
) -> list[dict[str, Any]]:
    violations: list[dict[str, Any]] = []
    symbols_tbl = _as_dict(feeder_cfg, "symbols")

    symbol = cfg.get("symbol") or cfg.get("lighter_symbol")
    shm_enabled = bool(
        cfg.get("shm_enabled")
        or _get_nested(cfg, ("shm_book_feed", "enabled"))
    )
    sym_id = cfg.get("symbol_id")
    if sym_id is None:
        sym_id = _get_nested(cfg, ("shm_book_feed", "symbol_id"))

    if shm_enabled and symbol:
        feeder_sid = symbols_tbl.get(str(symbol))
        if feeder_sid != sym_id:
            violations.append({
                "check": "feeder_alignment",
                "code": "symbol_id_mismatch",
                "file": toml_path.name,
                "symbol": str(symbol),
                "strategy_symbol_id": sym_id,
                "feeder_symbol_id": feeder_sid,
            })

    shm_tbl = cfg.get("shm_book_feed")
    if isinstance(shm_tbl, dict) and shm_tbl.get("enabled") and "hl_dex" in cfg:
        hl_dex_str = str(cfg.get("hl_dex") or "").lower()
        exp_pri_sec = {
            "arcus": "arcus",
            "xyz": "tradexyz",
            "io": "entropy",
        }.get(hl_dex_str)
        pri_id = shm_tbl.get("entropy_exchange_id", 9)
        lt_id = shm_tbl.get("lighter_exchange_id", 2)
        if exp_pri_sec and (not _is_strict_int(pri_id) or EXCH_ID_TO_FEEDER_SECTION.get(pri_id) != exp_pri_sec):
            violations.append({
                "check": "feeder_alignment",
                "code": "shm_primary_exchange_mismatch",
                "file": toml_path.name,
                "hl_dex": hl_dex_str,
                "entropy_exchange_id": pri_id,
                "expected_section": exp_pri_sec,
            })
        if not _is_strict_int(lt_id) or EXCH_ID_TO_FEEDER_SECTION.get(lt_id) != "lighter":
            violations.append({
                "check": "feeder_alignment",
                "code": "shm_lighter_exchange_mismatch",
                "file": toml_path.name,
                "lighter_exchange_id": lt_id,
                "expected_section": "lighter",
            })

    # Arcus leg
    arc_sym = cfg.get("arcus_symbol")
    if arc_sym and symbol:
        arc_sec = _as_dict(feeder_cfg, "arcus")
        if not arc_sec.get("feeder_enabled"):
            violations.append({
                "check": "feeder_alignment",
                "code": "arcus_feeder_disabled",
                "file": toml_path.name,
            })
        elif _as_dict(arc_sec, "feeder_symbols").get(str(symbol)) != str(arc_sym):
            violations.append({
                "check": "feeder_alignment",
                "code": "missing_arcus_feeder_symbol",
                "file": toml_path.name,
                "symbol": str(symbol),
                "expected": str(arc_sym),
            })

    # Hyperliquid / TradeXYZ / Entropy / Arcus leg
    hl_coin = cfg.get("hl_coin")
    if hl_coin and symbol:
        hl_dex = str(cfg.get("hl_dex") or "").lower()
        if hl_dex == "arcus":
            arc_sec = _as_dict(feeder_cfg, "arcus")
            if not arc_sec.get("feeder_enabled"):
                violations.append({
                    "check": "feeder_alignment",
                    "code": "arcus_feeder_disabled",
                    "file": toml_path.name,
                })
            elif _as_dict(arc_sec, "feeder_symbols").get(str(symbol)) != str(hl_coin):
                violations.append({
                    "check": "feeder_alignment",
                    "code": "missing_arcus_feeder_symbol",
                    "file": toml_path.name,
                    "symbol": str(symbol),
                    "expected": str(hl_coin),
                })
        else:
            sec_name = "tradexyz" if hl_dex == "xyz" else ("entropy" if hl_dex == "io" else "hyperliquid")
            hl_sec = _as_dict(feeder_cfg, sec_name)
            if not hl_sec.get("feeder_enabled"):
                violations.append({
                    "check": "feeder_alignment",
                    "code": "hl_feeder_disabled",
                    "file": toml_path.name,
                    "section": sec_name,
                })
            if hl_sec.get("feeder_fast_book") is not True:
                violations.append({
                    "check": "feeder_alignment",
                    "code": "feeder_fast_book_not_enabled",
                    "file": toml_path.name,
                    "symbol": str(symbol),
                    "section": sec_name,
                })
            if _as_dict(hl_sec, "feeder_symbols").get(str(symbol)) != str(hl_coin):
                violations.append({
                    "check": "feeder_alignment",
                    "code": "missing_hl_feeder_symbol",
                    "file": toml_path.name,
                    "section": sec_name,
                    "symbol": str(symbol),
                    "expected": str(hl_coin),
                })

    # Lighter Core vs Robinhood leg
    lig_mkt = cfg.get("lighter_rh_market_id")
    lig_sec_name = "lighter"
    if lig_mkt is not None:
        dom = str(cfg.get("lighter_domain") or "robinhood").lower()
        lig_sec_name = "lighter" if dom == "core" else "lighter_robinhood"
    elif cfg.get("lighter_market_id") is not None:
        lig_mkt = cfg.get("lighter_market_id")
        lig_sec_name = "lighter"

    if lig_mkt is not None and symbol:
        lig_sec = _as_dict(feeder_cfg, lig_sec_name)
        merged_syms: dict[str, Any] = {}
        for key in ("feeder_public_symbols", "feeder_symbols"):
            sub = lig_sec.get(key)
            if isinstance(sub, dict):
                merged_syms.update(sub)
        if not lig_sec.get("feeder_enabled"):
            violations.append({
                "check": "feeder_alignment",
                "code": "lighter_feeder_disabled",
                "file": toml_path.name,
                "section": lig_sec_name,
            })
        elif str(merged_syms.get(str(symbol), "")) != str(lig_mkt):
            violations.append({
                "check": "feeder_alignment",
                "code": "missing_lighter_feeder_market",
                "file": toml_path.name,
                "section": lig_sec_name,
                "symbol": str(symbol),
                "expected_market_id": str(lig_mkt),
                "actual_market_id": merged_syms.get(str(symbol)),
            })

    if "arms" in cfg:
        raw_arms = cfg["arms"]
        if not isinstance(raw_arms, list) or not raw_arms:
            violations.append({
                "check": "feeder_alignment",
                "code": "malformed_arm_entry",
                "file": toml_path.name,
            })
        else:
            violations.extend(_check_multi_arm_feeder_alignment(toml_path, raw_arms, feeder_cfg, cfg))
    if "arm" in cfg:
        raw_arm = cfg["arm"]
        if not isinstance(raw_arm, dict) or not raw_arm:
            violations.append({
                "check": "feeder_alignment",
                "code": "malformed_arm_entry",
                "file": toml_path.name,
            })
        else:
            violations.extend(_check_multi_arm_feeder_alignment(toml_path, [raw_arm], feeder_cfg, cfg))

    if "pairs" in cfg:
        raw_pairs = cfg["pairs"]
        if not isinstance(raw_pairs, list) or not raw_pairs:
            violations.append({
                "check": "feeder_alignment",
                "code": "malformed_pair_entry",
                "file": toml_path.name,
            })
        else:
            violations.extend(_check_pair_basis_feeder_alignment(toml_path, raw_pairs, feeder_cfg, cfg))
    elif isinstance(cfg.get("primary"), dict) and isinstance(cfg.get("hedge"), dict):
        violations.extend(_check_pair_basis_single_feeder_alignment(toml_path, cfg, feeder_cfg))

    if "symbols" in cfg and isinstance(cfg.get("base"), dict):
        raw_symbols = cfg["symbols"]
        if not isinstance(raw_symbols, list) or not raw_symbols:
            violations.append({
                "check": "feeder_alignment",
                "code": "malformed_symbol_entry",
                "file": toml_path.name,
            })
        else:
            violations.extend(_check_arcus_xyz_portfolio_feeder_alignment(toml_path, raw_symbols, feeder_cfg, cfg))

    return violations


_PAIR_VENUE_TO_FEEDER_SECTION: dict[str, str] = {
    "arcus": "arcus",
    "hyperliquid": "hyperliquid",
    "trade_xyz": "tradexyz",
    "tradexyz": "tradexyz",
    "entropy": "entropy",
    "lighter": "lighter",
    "lighter_robinhood": "lighter_robinhood",
    "lighter_rh": "lighter_robinhood",
}


def _feeder_id_to_symbol_map(feeder_cfg: dict[str, Any]) -> dict[int, str]:
    out: dict[int, str] = {}
    for sym, sid in _as_dict(feeder_cfg, "symbols").items():
        if _is_strict_int(sid) and isinstance(sym, str) and sym.strip():
            out[sid] = sym.strip()
    return out


def _check_pair_basis_leg_feeder(
    violations: list[dict[str, Any]],
    *,
    toml_path: Path,
    pair_id: str,
    role: str,
    venue: str,
    market: str,
    feeder_sym: str | None,
    feeder_cfg: dict[str, Any],
) -> None:
    sec_name = _PAIR_VENUE_TO_FEEDER_SECTION.get(venue.strip().lower().replace("-", "_"))
    if not sec_name:
        return
    sec = _as_dict(feeder_cfg, sec_name)
    if not sec.get("feeder_enabled"):
        violations.append({
            "check": "feeder_alignment",
            "code": "pair_exchange_feeder_disabled",
            "file": toml_path.name,
            "pair_id": pair_id,
            "role": role,
            "section": sec_name,
        })
        return
    if sec_name in ("hyperliquid", "tradexyz", "entropy") and sec.get("feeder_fast_book") is not True:
        violations.append({
            "check": "feeder_alignment",
            "code": "feeder_fast_book_not_enabled",
            "file": toml_path.name,
            "pair_id": pair_id,
            "symbol": feeder_sym or market,
            "section": sec_name,
        })
    if feeder_sym and market:
        merged_syms: dict[str, Any] = {}
        for key in ("feeder_public_symbols", "feeder_symbols"):
            sub = sec.get(key)
            if isinstance(sub, dict):
                merged_syms.update(sub)
        actual = merged_syms.get(feeder_sym)
        if actual is None or str(actual).strip() != market:
            violations.append({
                "check": "feeder_alignment",
                "code": "missing_pair_feeder_symbol",
                "file": toml_path.name,
                "pair_id": pair_id,
                "role": role,
                "section": sec_name,
                "symbol": feeder_sym,
                "expected": market,
                "actual": actual,
            })


def _resolve_pair_shm_symbol_id(
    slot_sid: Any,
    pri_sid: Any,
    hdg_sid: Any,
) -> tuple[Any, bool]:
    """Return `(symbol_id, conflicted)` matching `PairBasisConfig` / `PairPortfolioConfig`."""
    if slot_sid is not None:
        return slot_sid, False
    if pri_sid is not None and hdg_sid is not None and pri_sid != hdg_sid:
        return pri_sid, True
    if pri_sid is not None:
        return pri_sid, False
    return hdg_sid, False


def _check_pair_basis_feeder_alignment(
    toml_path: Path,
    pairs: list[Any],
    feeder_cfg: dict[str, Any],
    cfg: dict[str, Any],
) -> list[dict[str, Any]]:
    violations: list[dict[str, Any]] = []
    id_to_sym = _feeder_id_to_symbol_map(feeder_cfg)
    base_tbl = _as_dict(cfg, "base")
    base_pri = _as_dict(base_tbl, "primary")
    base_hdg = _as_dict(base_tbl, "hedge")
    base_shm = bool(
        str(base_tbl.get("shm_bbo_path") or "").strip()
        or str(base_tbl.get("shm_depth_path") or "").strip()
    )

    for idx, slot in enumerate(pairs):
        if not isinstance(slot, dict):
            violations.append({
                "check": "feeder_alignment",
                "code": "malformed_pair_entry",
                "file": toml_path.name,
                "pair_index": idx,
            })
            continue
        pair_id = str(slot.get("pair_id") or f"pair[{idx}]")
        slot_shm = base_shm or bool(
            str(slot.get("shm_bbo_path") or "").strip()
            or str(slot.get("shm_depth_path") or "").strip()
        )
        if not slot_shm:
            continue
        sid, conflicted = _resolve_pair_shm_symbol_id(
            slot.get("shm_symbol_id"),
            base_pri.get("shm_symbol_id"),
            base_hdg.get("shm_symbol_id"),
        )
        feeder_sym = None if conflicted else (id_to_sym.get(sid) if _is_strict_int(sid) else None)
        if feeder_sym is None:
            violations.append({
                "check": "feeder_alignment",
                "code": "symbol_id_mismatch",
                "file": toml_path.name,
                "pair_id": pair_id,
                "strategy_symbol_id": sid,
                "feeder_symbol_id": None,
            })
        for role, vkey, mkey, base_leg in (
            ("primary", "primary_venue", "primary_market", base_pri),
            ("hedge", "hedge_venue", "hedge_market", base_hdg),
        ):
            venue = str(slot.get(vkey) or base_leg.get("venue") or "").strip()
            market = str(slot.get(mkey) or base_leg.get("market") or "").strip()
            _check_pair_basis_leg_feeder(
                violations,
                toml_path=toml_path,
                pair_id=pair_id,
                role=role,
                venue=venue,
                market=market,
                feeder_sym=feeder_sym,
                feeder_cfg=feeder_cfg,
            )
    return violations


def _check_pair_basis_single_feeder_alignment(
    toml_path: Path,
    cfg: dict[str, Any],
    feeder_cfg: dict[str, Any],
) -> list[dict[str, Any]]:
    shm_enabled = bool(
        str(cfg.get("shm_bbo_path") or "").strip()
        or str(cfg.get("shm_depth_path") or "").strip()
    )
    if not shm_enabled:
        return []
    violations: list[dict[str, Any]] = []
    id_to_sym = _feeder_id_to_symbol_map(feeder_cfg)
    pair_id = str(cfg.get("pair_id") or toml_path.stem)
    pri_tbl = _as_dict(cfg, "primary")
    hdg_tbl = _as_dict(cfg, "hedge")
    sid, conflicted = _resolve_pair_shm_symbol_id(
        cfg.get("shm_symbol_id"),
        pri_tbl.get("shm_symbol_id"),
        hdg_tbl.get("shm_symbol_id"),
    )
    feeder_sym = None if conflicted else (id_to_sym.get(sid) if _is_strict_int(sid) else None)
    if feeder_sym is None:
        violations.append({
            "check": "feeder_alignment",
            "code": "symbol_id_mismatch",
            "file": toml_path.name,
            "pair_id": pair_id,
            "strategy_symbol_id": sid,
            "feeder_symbol_id": None,
        })
    for role, leg in (("primary", pri_tbl), ("hedge", hdg_tbl)):
        _check_pair_basis_leg_feeder(
            violations,
            toml_path=toml_path,
            pair_id=pair_id,
            role=role,
            venue=str(leg.get("venue") or "").strip(),
            market=str(leg.get("market") or "").strip(),
            feeder_sym=feeder_sym,
            feeder_cfg=feeder_cfg,
        )
    return violations


def _check_arcus_xyz_portfolio_feeder_alignment(
    toml_path: Path,
    symbols: list[Any],
    feeder_cfg: dict[str, Any],
    cfg: dict[str, Any],
) -> list[dict[str, Any]]:
    violations: list[dict[str, Any]] = []
    id_to_sym = _feeder_id_to_symbol_map(feeder_cfg)
    base_tbl = _as_dict(cfg, "base")
    base_dex = str(base_tbl.get("hl_dex") or "").strip().lower()
    base_shm = bool(
        base_tbl.get("shm_enabled")
        or _get_nested(base_tbl, ("shm_book_feed", "enabled"))
        or str(base_tbl.get("shm_bbo_path") or "").strip()
    )
    for idx, slot in enumerate(symbols):
        if not isinstance(slot, dict):
            violations.append({
                "check": "feeder_alignment",
                "code": "malformed_symbol_entry",
                "file": toml_path.name,
                "symbol_index": idx,
            })
            continue
        slot_shm = base_shm or bool(
            slot.get("shm_enabled")
            or _get_nested(slot, ("shm_book_feed", "enabled"))
            or str(slot.get("shm_bbo_path") or "").strip()
        )
        if not slot_shm:
            continue
        sid = slot.get("shm_symbol_id")
        feeder_sym = id_to_sym.get(sid) if _is_strict_int(sid) else None
        slot_id = str(slot.get("arcus_symbol") or slot.get("hl_coin") or f"symbol[{idx}]")
        if feeder_sym is None:
            violations.append({
                "check": "feeder_alignment",
                "code": "symbol_id_mismatch",
                "file": toml_path.name,
                "symbol": slot_id,
                "strategy_symbol_id": sid,
                "feeder_symbol_id": None,
            })
        arc_sym = str(slot.get("arcus_symbol") or "").strip()
        if arc_sym:
            _check_pair_basis_leg_feeder(
                violations,
                toml_path=toml_path,
                pair_id=slot_id,
                role="primary",
                venue="arcus",
                market=arc_sym,
                feeder_sym=feeder_sym,
                feeder_cfg=feeder_cfg,
            )
        hl_coin = str(slot.get("hl_coin") or "").strip()
        if hl_coin:
            hl_dex = str(slot.get("hl_dex") or base_dex).strip().lower()
            hl_venue = "trade_xyz" if hl_dex == "xyz" else ("entropy" if hl_dex == "io" else "hyperliquid")
            _check_pair_basis_leg_feeder(
                violations,
                toml_path=toml_path,
                pair_id=slot_id,
                role="hedge",
                venue=hl_venue,
                market=hl_coin,
                feeder_sym=feeder_sym,
                feeder_cfg=feeder_cfg,
            )
    return violations


def _is_strict_int(val: Any) -> TypeGuard[int]:
    return isinstance(val, int) and not isinstance(val, bool)


def _infer_arm_target_exchange_id(cfg: dict[str, Any], arm: dict[str, Any]) -> Any:
    exch_id = arm.get("target_exchange_id")
    if exch_id is not None:
        return exch_id
    raw_domain = str(cfg.get("lighter_domain") or "").strip().lower()
    if raw_domain == "robinhood":
        return 8
    if raw_domain == "core":
        return 2
    return None


def _check_multi_arm_feeder_alignment(
    toml_path: Path,
    arms: list[Any],
    feeder_cfg: dict[str, Any],
    parent_cfg: dict[str, Any] | None = None,
) -> list[dict[str, Any]]:
    """Verify multi-arm strategy configs (e.g. Track 3) against `feeder.toml`."""
    violations: list[dict[str, Any]] = []
    symbols_tbl = _as_dict(feeder_cfg, "symbols")

    for idx, arm in enumerate(arms):
        if not isinstance(arm, dict):
            violations.append({
                "check": "feeder_alignment",
                "code": "malformed_arm_entry",
                "file": toml_path.name,
                "arm_index": idx,
            })
            continue
        raw_sym = arm.get("symbol")
        sym_key = raw_sym.strip() if isinstance(raw_sym, str) else ""
        if not sym_key:
            violations.append({
                "check": "feeder_alignment",
                "code": "missing_arm_field",
                "file": toml_path.name,
                "arm_index": idx,
                "field": "symbol",
            })

        arm_sid = arm.get("symbol_id")
        if arm_sid is None:
            violations.append({
                "check": "feeder_alignment",
                "code": "missing_arm_field",
                "file": toml_path.name,
                "arm_index": idx,
                "field": "symbol_id",
            })
        elif not _is_strict_int(arm_sid):
            violations.append({
                "check": "feeder_alignment",
                "code": "symbol_id_mismatch",
                "file": toml_path.name,
                "symbol": sym_key,
                "strategy_symbol_id": arm_sid,
                "feeder_symbol_id": symbols_tbl.get(sym_key) if sym_key else None,
            })
        elif sym_key:
            feeder_sid = symbols_tbl.get(sym_key)
            if not _is_strict_int(feeder_sid) or feeder_sid != arm_sid:
                violations.append({
                    "check": "feeder_alignment",
                    "code": "symbol_id_mismatch",
                    "file": toml_path.name,
                    "symbol": sym_key,
                    "strategy_symbol_id": arm_sid,
                    "feeder_symbol_id": feeder_sid,
                })

        exch_checks: list[tuple[str, Any]] = []
        if arm.get("target_exchange_id") is None:
            violations.append({
                "check": "feeder_alignment",
                "code": "missing_arm_field",
                "file": toml_path.name,
                "arm_index": idx,
                "symbol": sym_key,
                "field": "target_exchange_id",
            })
            inferred = _infer_arm_target_exchange_id(parent_cfg or {}, arm)
            if inferred is not None:
                exch_checks.append(("target", inferred))
        else:
            exch_checks.append(("target", arm.get("target_exchange_id")))

        ref_ids = arm.get("ref_exchange_ids")
        if ref_ids is not None:
            if not isinstance(ref_ids, list):
                violations.append({
                    "check": "feeder_alignment",
                    "code": "malformed_arm_field",
                    "file": toml_path.name,
                    "arm_index": idx,
                    "symbol": sym_key,
                    "field": "ref_exchange_ids",
                })
            else:
                for ref_id in ref_ids:
                    exch_checks.append(("reference", ref_id))

        for role, exch_id in exch_checks:
            if not _is_strict_int(exch_id) or exch_id not in EXCH_ID_TO_FEEDER_SECTION:
                violations.append({
                    "check": "feeder_alignment",
                    "code": "unknown_arm_exchange_id",
                    "file": toml_path.name,
                    "symbol": sym_key,
                    "role": role,
                    "exchange_id": exch_id,
                })
                continue
            sec_name = EXCH_ID_TO_FEEDER_SECTION[exch_id]
            sec = _as_dict(feeder_cfg, sec_name)
            if not sec.get("feeder_enabled"):
                violations.append({
                    "check": "feeder_alignment",
                    "code": "arm_exchange_feeder_disabled",
                    "file": toml_path.name,
                    "symbol": sym_key,
                    "role": role,
                    "section": sec_name,
                })
                continue
            if (
                role == "target"
                and sec_name in ("hyperliquid", "tradexyz", "entropy")
                and sec.get("feeder_fast_book") is not True
            ):
                violations.append({
                    "check": "feeder_alignment",
                    "code": "feeder_fast_book_not_enabled",
                    "file": toml_path.name,
                    "symbol": sym_key,
                    "section": sec_name,
                })
            merged_syms: dict[str, Any] = {}
            for key in ("feeder_public_symbols", "feeder_symbols"):
                sub = sec.get(key)
                if isinstance(sub, dict):
                    merged_syms.update(sub)
            if sym_key and not str(merged_syms.get(sym_key, "")).strip():
                violations.append({
                    "check": "feeder_alignment",
                    "code": "missing_arm_feeder_symbol",
                    "file": toml_path.name,
                    "symbol": sym_key,
                    "role": role,
                    "section": sec_name,
                })

    return violations


def check_writable_paths(
    toml_path: Path,
    cfg: dict[str, Any],
    service_info: dict[str, Any] | None,
    *,
    service_user: str | None = None,
    var_lib_root: Path = Path("/var/lib"),
) -> list[dict[str, Any]]:
    violations: list[dict[str, Any]] = []
    targets: list[tuple[str, Path]] = []
    seen_targets: set[tuple[str, Path]] = set()
    scopes: list[tuple[str, dict[str, Any]]] = [("", cfg)]
    base_tbl = _as_dict(cfg, "base")
    if base_tbl:
        scopes.append(("base.", base_tbl))
    working_dir_raw = service_info.get("working_directory", "") if service_info else ""
    working_dir_candidate = (
        Path(working_dir_raw.strip())
        if isinstance(working_dir_raw, str) and working_dir_raw.strip()
        else None
    )
    working_dir = working_dir_candidate if working_dir_candidate and working_dir_candidate.is_absolute() else None

    for prefix, scope in scopes:
        for key_path in WRITABLE_FILE_KEYS:
            val = _get_nested(scope, key_path)
            if isinstance(val, str) and val.strip():
                raw_path = Path(val.strip())
                resolved_path = (
                    (working_dir / raw_path) if (working_dir is not None and not raw_path.is_absolute()) else raw_path
                )
                item = (prefix + ".".join(key_path), resolved_path.parent)
                if item not in seen_targets:
                    seen_targets.add(item)
                    targets.append(item)
        for key_path in WRITABLE_DIR_KEYS:
            val = _get_nested(scope, key_path)
            if isinstance(val, str) and val.strip():
                raw_path = Path(val.strip())
                resolved_path = (
                    (working_dir / raw_path) if (working_dir is not None and not raw_path.is_absolute()) else raw_path
                )
                item = (prefix + ".".join(key_path), resolved_path)
                if item not in seen_targets:
                    seen_targets.add(item)
                    targets.append(item)

    eff_user = service_user if service_user is not None else (service_info["user"] if service_info else "")
    uid_gids: tuple[int, set[int]] | None = None
    if eff_user:
        uid_gids = _resolve_user_ids(
            eff_user,
            service_info["group"] if service_info else "",
            service_info["supplementary_groups"] if service_info else [],
        )
        if uid_gids is None:
            violations.append({
                "check": "writable_paths",
                "code": "unknown_service_user",
                "file": toml_path.name,
                "user": eff_user,
            })

    rw_roots: list[Path] = []
    if service_info and service_info["protect_system"] == "strict":
        rw_roots.extend(Path(p) for p in service_info["read_write_paths"])
        rw_roots.extend(var_lib_root / sd for sd in service_info["state_directories"])

    for key_label, dir_path in targets:
        if not dir_path.exists():
            violations.append({
                "check": "writable_paths",
                "code": "missing_writable_dir",
                "file": toml_path.name,
                "key": key_label,
                "dir": str(dir_path),
            })
        elif not eff_user or uid_gids is not None:
            if not _can_write_execute_dir(dir_path, uid_gids):
                violations.append({
                    "check": "writable_paths",
                    "code": "dir_not_writable_by_service_user",
                    "file": toml_path.name,
                    "key": key_label,
                    "dir": str(dir_path),
                    "user": eff_user or "current",
                })

        if service_info and service_info["protect_system"] == "strict":
            if not any(_is_subpath(dir_path, root) for root in rw_roots):
                violations.append({
                    "check": "writable_paths",
                    "code": "dir_outside_systemd_read_write_paths",
                    "file": toml_path.name,
                    "unit": service_info["unit"],
                    "key": key_label,
                    "dir": str(dir_path),
                })
    return violations


_READONLY_SHADOW_BINS = frozenset({"track01_track02_shadow"})
_READONLY_EXEC_FLAGS = frozenset({
    "--shadow",
    "--check",
    "--canary-preflight",
    "--portfolio-shadow",
    "--portfolio-check",
    "--portfolio-preflight",
})
_LIVE_EXEC_FLAGS = frozenset({
    "--live",
    "--canary",
    "--testnet",
    "--flatten-once",
    "--portfolio-canary",
    "--portfolio-flatten-once",
})


def _unwrap_exec_tokens(tokens: list[str]) -> list[str]:
    """Strip a leading `release-lock-exec.sh` mutex wrapper to inspect the target command."""
    if tokens and Path(tokens[0].lstrip("-@:+!")).name == "release-lock-exec.sh" and len(tokens) > 1:
        return tokens[1:]
    return tokens


def _is_non_live_shadow_service(svc_info: dict[str, Any] | None) -> bool:
    """Return True only when every ExecStart in a unit is provably read-only/shadow."""
    if not svc_info:
        return False
    exec_starts = svc_info.get("exec_starts")
    if not isinstance(exec_starts, list) or not exec_starts:
        return False
    for raw_cmd in exec_starts:
        if not isinstance(raw_cmd, str) or not raw_cmd.strip():
            return False
        try:
            tokens = _unwrap_exec_tokens(shlex.split(raw_cmd))
        except ValueError:
            return False
        if not tokens:
            return False
        exe_token = tokens[0].lstrip("-@:+!")
        exe_name = Path(exe_token).name if exe_token else ""
        arg_set = set(tokens[1:])
        if arg_set & _LIVE_EXEC_FLAGS:
            return False
        if exe_name in _READONLY_SHADOW_BINS:
            continue
        if arg_set & _READONLY_EXEC_FLAGS:
            continue
        return False
    return True


def _extract_python_script_arg(tokens: list[str]) -> str | None:
    """Return the script path passed to a Python interpreter invocation, if any."""
    i = 1
    while i < len(tokens):
        tok = tokens[i]
        if tok in {"-c", "-m", "--"}:
            return None
        if tok in {"-W", "-X"}:
            i += 2
            continue
        if tok.startswith("-"):
            i += 1
            continue
        return tok
    return None


def _resolve_release_relpath(raw_token: str, prefixes: tuple[str, ...]) -> str | None:
    for prefix in prefixes:
        if raw_token.startswith(prefix):
            return raw_token[len(prefix) :]
    return None


def check_release_executables(
    service: dict[str, Any], release_dir: Path | None
) -> list[dict[str, Any]]:
    """Verify every `/opt/aleph-tx/current/...` executable or script in a unit exists in `release_dir`."""
    if release_dir is None:
        return []
    release_root = release_dir.resolve(strict=False)
    prefixes_list = ["/opt/aleph-tx/current/"]
    if release_dir.parent.name == "releases":
        alt = f"{release_dir.parent.parent}/current/"
        if alt not in prefixes_list:
            prefixes_list.append(alt)
    prefixes = tuple(prefixes_list)

    seen: set[tuple[str, bool]] = set()
    targets: list[tuple[str, bool]] = []
    commands = [*(service.get("exec_start_pre") or []), *(service.get("exec_starts") or [])]
    for raw_cmd in commands:
        if not isinstance(raw_cmd, str) or not raw_cmd.strip():
            continue
        try:
            tokens = shlex.split(raw_cmd)
        except ValueError:
            continue
        if not tokens:
            continue
        first_exe = tokens[0].lstrip("-@:+!")
        if first_exe:
            rel = _resolve_release_relpath(first_exe, prefixes)
            if rel is not None and (rel, True) not in seen:
                seen.add((rel, True))
                targets.append((rel, True))
        unwrapped = _unwrap_exec_tokens(tokens)
        if unwrapped is not tokens and unwrapped:
            inner_exe = unwrapped[0].lstrip("-@:+!")
            rel = _resolve_release_relpath(inner_exe, prefixes)
            if rel is not None and (rel, True) not in seen:
                seen.add((rel, True))
                targets.append((rel, True))
        active = unwrapped if unwrapped else tokens
        active_exe = active[0].lstrip("-@:+!")
        if active_exe and Path(active_exe).name.startswith("python"):
            script_arg = _extract_python_script_arg(active)
            if script_arg:
                rel = _resolve_release_relpath(script_arg, prefixes)
                if rel is not None and (rel, False) not in seen:
                    seen.add((rel, False))
                    targets.append((rel, False))

    violations: list[dict[str, Any]] = []
    for rel, require_exec in targets:
        if not rel or rel.startswith("/") or ".." in Path(rel).parts:
            violations.append({
                "check": "release_executables",
                "code": "missing_release_binary",
                "unit": service["unit"],
                "path": rel,
            })
            continue
        candidate = release_dir / rel
        resolved = candidate.resolve(strict=False)
        try:
            resolved.relative_to(release_root)
        except ValueError:
            violations.append({
                "check": "release_executables",
                "code": "missing_release_binary",
                "unit": service["unit"],
                "path": rel,
            })
            continue
        if not candidate.is_file():
            violations.append({
                "check": "release_executables",
                "code": "missing_release_binary",
                "unit": service["unit"],
                "path": rel,
            })
            continue
        if require_exec:
            try:
                mode = candidate.stat().st_mode
            except OSError:
                mode = 0
            if (mode & 0o555) != 0o555:
                violations.append({
                    "check": "release_executables",
                    "code": "non_executable_release_binary",
                    "unit": service["unit"],
                    "path": rel,
                })
    return violations


def _expand_cpu_affinity_tokens(tokens: list[str]) -> tuple[list[int], list[str]]:
    cpus: list[int] = []
    invalid: list[str] = []
    for raw in tokens:
        if raw.lower() == "numa":
            continue
        if "-" in raw:
            parts = raw.split("-", 1)
            if len(parts) == 2 and parts[0].isdigit() and parts[1].isdigit():
                lo, hi = int(parts[0]), int(parts[1])
                if lo <= hi:
                    cpus.extend(range(lo, hi + 1))
                    continue
            invalid.append(raw)
        elif raw.isdigit():
            cpus.append(int(raw))
        else:
            invalid.append(raw)
    return cpus, invalid


def check_cpu_affinity(service: dict[str, Any], cpu_count: int | None) -> list[dict[str, Any]]:
    """Reject effective `CPUAffinity` pinning to nonexistent CPU indices on the host."""
    if cpu_count is None or cpu_count <= 0:
        return []
    tokens = service.get("cpu_affinity") or []
    if not tokens:
        return []
    cpus, invalid = _expand_cpu_affinity_tokens(tokens)
    violations: list[dict[str, Any]] = []
    for bad in invalid:
        violations.append({
            "check": "cpu_affinity",
            "code": "invalid_cpu_affinity",
            "unit": service["unit"],
            "token": bad,
            "cpu_count": cpu_count,
        })
    oob = sorted({c for c in cpus if c >= cpu_count})
    if oob:
        violations.append({
            "check": "cpu_affinity",
            "code": "cpu_affinity_out_of_range",
            "unit": service["unit"],
            "cpus": oob,
            "cpu_count": cpu_count,
        })
    return violations


def check_account_locks(service: dict[str, Any], var_lib_root: Path) -> list[dict[str, Any]]:
    """Audit the shared lock root before either live route enters its systemd namespace."""
    if _is_non_live_shadow_service(service):
        return []
    unit = service["unit"]
    if unit not in {
        "aleph-tx-pair-basis.service",
        "aleph-tx-arcus-xyz.service",
        "aleph-tx-live.service",
    }:
        for cmd in service["exec_starts"]:
            try:
                tokens = _unwrap_exec_tokens(shlex.split(cmd))
            except ValueError:
                continue
            if tokens and Path(tokens[0].lstrip("-@:+!")).name in {
                "pair_basis",
                "arcus_xyz_basis",
                "lighter_inventory_mm",
            }:
                break
        else:
            return []

    trader = "aleph-tx-trader"
    root = var_lib_root / "aleph-tx" / "locks"
    codes: list[str] = []
    if service["user"] != trader:
        codes.append("wrong_account_lock_service_user")
    if service["protect_system"] == "strict" and "/var/lib/aleph-tx/locks" not in service["read_write_paths"]:
        codes.append("missing_account_lock_read_write_path")
    try:
        parent = root.parent.lstat()
        if not stat.S_ISDIR(parent.st_mode):
            codes.append("invalid_account_lock_dir")
        else:
            entry = root.lstat()
            if not stat.S_ISDIR(entry.st_mode):
                codes.append("invalid_account_lock_dir")
            else:
                if stat.S_IMODE(entry.st_mode) != 0o700:
                    codes.append("wrong_account_lock_mode")
                identity = _resolve_user_ids(trader, service["group"], service["supplementary_groups"])
                if identity is None or entry.st_uid != identity[0]:
                    codes.append("wrong_account_lock_owner")
                elif not _dir_mode_allows(parent, identity, os.X_OK):
                    codes.append("inaccessible_account_lock_parent")
    except FileNotFoundError:
        codes.append("missing_account_lock_dir")
    except OSError:
        codes.append("inaccessible_account_lock_dir")
    return [{"check": "account_locks", "code": code, "unit": unit, "dir": str(root)} for code in codes]


def _is_live_strategy_cfg(cfg: dict[str, Any]) -> bool:
    """Return True when a strategy or portfolio config is enabled for live order placement."""
    base = _as_dict(cfg, "base")
    base_dry = cfg.get("dry_run") is True or base.get("dry_run") is True
    base_disabled = cfg.get("live_enabled") is False or base.get("live_enabled") is False
    if not base_dry and not base_disabled:
        return True
    # Respect per-slot live overrides inside portfolio configs (`[[pairs]]` / `[[symbols]]`).
    for list_key in ("pairs", "symbols"):
        entries = cfg.get(list_key)
        if not isinstance(entries, list):
            continue
        for slot in entries:
            if not isinstance(slot, dict):
                continue
            slot_dry = slot.get("dry_run", base_dry)
            slot_enabled = slot.get("live_enabled", not base_disabled)
            if slot_dry is not True and slot_enabled is not False:
                return True
    return False


def _canonical_int_token(raw: str) -> str:
    val = raw.strip()
    if not val:
        return ""
    if re.fullmatch(r"[0-9]+", val):
        return str(int(val))
    return val


def _merged_feeder_symbols(feeder_cfg: dict[str, Any] | None, sec_name: str) -> dict[str, Any]:
    if not isinstance(feeder_cfg, dict):
        return {}
    sec_tbl = _as_dict(feeder_cfg, sec_name)
    merged: dict[str, Any] = {}
    for key in ("feeder_public_symbols", "feeder_symbols"):
        sub = sec_tbl.get(key)
        if isinstance(sub, dict):
            merged.update(sub)
    return merged


def _canonicalize_market_key(
    venue_domain: str,
    raw_market: str,
    feeder_cfg: dict[str, Any] | None = None,
) -> str:
    market = raw_market.strip()
    if not market:
        return ""
    if venue_domain == "tradexyz":
        if market.lower().startswith("xyz:"):
            market = market[4:].strip()
        return market.upper()
    if venue_domain == "entropy":
        if market.lower().startswith("io:"):
            market = market[3:].strip()
        return market.upper()
    if venue_domain == "arcus":
        arc_syms = _merged_feeder_symbols(feeder_cfg, "arcus")
        mapped = arc_syms.get(market)
        if mapped is None:
            mapped = arc_syms.get(market.upper())
        if isinstance(mapped, str) and mapped.strip():
            market = mapped.strip()
        elif "-" not in market:
            market = f"{market}-USD"
        return market.upper()
    return market.upper()


def _normalize_hl_leg(
    raw_coin: str,
    raw_dex: str | None = None,
    feeder_cfg: dict[str, Any] | None = None,
) -> tuple[str, str] | None:
    coin = raw_coin.strip()
    if not coin:
        return None
    hl_dex = (raw_dex or "").strip().lower()
    coin_lower = coin.lower()
    if hl_dex == "arcus":
        venue_dom = "arcus"
    elif hl_dex == "xyz" or (not hl_dex and coin_lower.startswith("xyz:")):
        venue_dom = "tradexyz"
    elif hl_dex == "io" or (not hl_dex and coin_lower.startswith("io:")):
        venue_dom = "entropy"
    else:
        venue_dom = "hyperliquid"
    market_key = _canonicalize_market_key(venue_dom, coin, feeder_cfg)
    return (venue_dom, market_key) if market_key else None


def _resolve_symbol_by_id(
    symbol_id: Any,
    cfg: dict[str, Any],
    feeder_cfg: dict[str, Any] | None = None,
) -> str | None:
    if not _is_strict_int(symbol_id):
        return None
    for source in (cfg, feeder_cfg):
        if not isinstance(source, dict):
            continue
        for sym, sid in _as_dict(source, "symbols").items():
            if _is_strict_int(sid) and sid == symbol_id and isinstance(sym, str) and sym.strip():
                return sym.strip()
    return None


def _infer_lighter_domain(cfg: dict[str, Any], *, exchange_id: Any = None, default_domain: str = "core") -> str:
    if _is_strict_int(exchange_id) and exchange_id == 8:
        return "lighter:robinhood"
    dom = str(cfg.get("lighter_domain") or "").strip().lower()
    if dom in ("rh", "robinhood"):
        return "lighter:robinhood"
    if dom == "core":
        return "lighter:core"
    ws_url = str(_as_dict(cfg, "lighter").get("feeder_ws_url") or "").strip().lower()
    if "rh.lighter.xyz" in ws_url:
        return "lighter:robinhood"
    return "lighter:robinhood" if default_domain in ("rh", "robinhood") else "lighter:core"


def _resolve_env_for_toml(
    toml_path: Path,
    service_info: dict[str, Any] | None,
) -> dict[str, str]:
    """Load `.env` bindings referenced by a strategy's unit, falling back to `<stem>.env`."""
    env_paths: list[Path] = []
    etc_dir = toml_path.parent.resolve(strict=False)
    if service_info:
        for ref in service_info.get("env_refs", []):
            raw_candidate = Path(ref)
            if raw_candidate.name == "monitor.env" or _is_backup_or_ignored(raw_candidate):
                continue
            chosen: Path | None = None
            if not _is_subpath(raw_candidate, etc_dir):
                rebased = toml_path.parent / raw_candidate.name
                if rebased.is_file() and not _is_backup_or_ignored(rebased):
                    chosen = rebased
            if chosen is None and raw_candidate.is_file():
                chosen = raw_candidate
            if chosen is not None and chosen not in env_paths:
                env_paths.append(chosen)
    if not env_paths:
        stem_env = toml_path.with_suffix(".env")
        if stem_env.is_file() and stem_env.name != "monitor.env" and not _is_backup_or_ignored(stem_env):
            env_paths.append(stem_env)
    merged: dict[str, str] = {}
    for env_path in env_paths:
        merged.update(_parse_dotenv(env_path))
    return merged


def _normalize_pair_basis_leg(
    raw_venue: Any,
    raw_market: Any,
    feeder_cfg: dict[str, Any] | None = None,
) -> tuple[str, str] | None:
    if not isinstance(raw_venue, str) or not isinstance(raw_market, str):
        return None
    venue = raw_venue.strip().lower().replace("-", "_")
    market = raw_market.strip()
    if not venue or not market:
        return None
    if venue == "arcus":
        canon = _canonicalize_market_key("arcus", market, feeder_cfg)
        return ("arcus", canon) if canon else None
    if venue == "hyperliquid":
        return _normalize_hl_leg(market, "", feeder_cfg)
    if venue in ("trade_xyz", "tradexyz"):
        return _normalize_hl_leg(market, "xyz", feeder_cfg)
    if venue == "entropy":
        return _normalize_hl_leg(market, "io", feeder_cfg)
    if venue == "bulk":
        return ("bulk", market.upper())
    if venue == "lighter":
        return ("lighter:core", f"market:{_canonical_int_token(market)}")
    if venue in ("lighter_robinhood", "lighter_rh"):
        return ("lighter:robinhood", f"market:{_canonical_int_token(market)}")
    return None


def _extract_stp_legs(
    cfg: dict[str, Any],
    feeder_cfg: dict[str, Any] | None = None,
) -> list[tuple[str, str]]:
    """Extract canonical `(venue_domain, market_key)` trading legs from a strategy or portfolio TOML."""
    legs: list[tuple[str, str]] = []

    base_tbl = _as_dict(cfg, "base")

    # Multi-symbol `arcus_xyz_portfolio` TOML (`[base]` + `[[symbols]]`).
    raw_symbols = cfg.get("symbols")
    if base_tbl and isinstance(raw_symbols, list) and raw_symbols:
        base_dex = str(base_tbl.get("hl_dex") or "")
        for slot in raw_symbols:
            if not isinstance(slot, dict):
                continue
            slot_arc = slot.get("arcus_symbol")
            if isinstance(slot_arc, str) and slot_arc.strip():
                canon = _canonicalize_market_key("arcus", slot_arc, feeder_cfg)
                if canon:
                    legs.append(("arcus", canon))
            slot_hl = slot.get("hl_coin")
            if isinstance(slot_hl, str) and slot_hl.strip():
                hl_leg = _normalize_hl_leg(slot_hl, base_dex, feeder_cfg)
                if hl_leg is not None:
                    legs.append(hl_leg)

    # Multi-symbol `pair_basis_portfolio` TOML (`[base]` + `[[pairs]]`).
    raw_pairs = cfg.get("pairs")
    if base_tbl and isinstance(raw_pairs, list) and raw_pairs:
        base_pri = _as_dict(base_tbl, "primary")
        base_hdg = _as_dict(base_tbl, "hedge")
        for slot in raw_pairs:
            if not isinstance(slot, dict):
                continue
            p_leg = _normalize_pair_basis_leg(
                slot.get("primary_venue") or base_pri.get("venue"),
                slot.get("primary_market") or base_pri.get("market"),
                feeder_cfg,
            )
            if p_leg is not None:
                legs.append(p_leg)
            h_leg = _normalize_pair_basis_leg(
                slot.get("hedge_venue") or base_hdg.get("venue"),
                slot.get("hedge_market") or base_hdg.get("market"),
                feeder_cfg,
            )
            if h_leg is not None:
                legs.append(h_leg)

    # Single-pair `pair_basis` TOML (`[primary]` + `[hedge]` at top level).
    top_pri = _as_dict(cfg, "primary")
    top_hdg = _as_dict(cfg, "hedge")
    if top_pri and top_hdg:
        for spec_tbl in (top_pri, top_hdg):
            pb_leg = _normalize_pair_basis_leg(
                spec_tbl.get("venue"),
                spec_tbl.get("market"),
                feeder_cfg,
            )
            if pb_leg is not None:
                legs.append(pb_leg)

    arc_sym = cfg.get("arcus_symbol")
    if isinstance(arc_sym, str) and arc_sym.strip():
        canon = _canonicalize_market_key("arcus", arc_sym, feeder_cfg)
        if canon:
            legs.append(("arcus", canon))

    hl_coin = cfg.get("hl_coin")
    if isinstance(hl_coin, str) and hl_coin.strip():
        hl_leg = _normalize_hl_leg(hl_coin, str(cfg.get("hl_dex") or ""), feeder_cfg)
        if hl_leg is not None:
            legs.append(hl_leg)

    # Rust `Feeds::inventory_hedge: Option<HedgeLimits>` (`src/bin/lighter_inventory_mm/session.rs:52`,
    # `src/live_hedge.rs:40`, `#[serde(deny_unknown_fields)]`) has no `enabled` field: presence of
    # `[inventory_hedge]` activates hedging unless `strategy_mode = "quant"` or explicit `enabled = false`.
    hedge_tbl = _as_dict(cfg, "inventory_hedge")
    strategy_mode = str(cfg.get("strategy_mode") or "").strip().lower()
    if hedge_tbl and hedge_tbl.get("enabled") is not False and strategy_mode != "quant":
        mm_tbl_for_sym = _as_dict(cfg, "inventory_neutral_mm")
        hedge_coin = (
            hedge_tbl.get("coin")
            or hedge_tbl.get("symbol")
            or cfg.get("symbol")
            or _resolve_symbol_by_id(mm_tbl_for_sym.get("symbol_id"), cfg, feeder_cfg)
        )
        if isinstance(hedge_coin, str) and hedge_coin.strip():
            hedge_dex = str(hedge_tbl.get("hl_dex") or hedge_tbl.get("dex") or "")
            hedge_leg = _normalize_hl_leg(hedge_coin, hedge_dex, feeder_cfg)
            if hedge_leg is not None:
                legs.append(hedge_leg)

    has_explicit_lighter = False
    lig_rh_mkt = cfg.get("lighter_rh_market_id")
    if lig_rh_mkt is not None and not isinstance(lig_rh_mkt, bool):
        venue_dom = _infer_lighter_domain(cfg, default_domain="robinhood")
        legs.append((venue_dom, f"market:{_canonical_int_token(str(lig_rh_mkt))}"))
        has_explicit_lighter = True
    lig_mkt = cfg.get("lighter_market_id")
    if lig_mkt is not None and not isinstance(lig_mkt, bool):
        venue_dom = _infer_lighter_domain(cfg, default_domain="core")
        legs.append((venue_dom, f"market:{_canonical_int_token(str(lig_mkt))}"))
        has_explicit_lighter = True
    if not has_explicit_lighter:
        mm_tbl = _as_dict(cfg, "inventory_neutral_mm")
        mm_mkt = mm_tbl.get("market_id")
        lig_tbl = _as_dict(cfg, "lighter")
        lig_tbl_mkt = lig_tbl.get("market_id")
        top_mkt = cfg.get("market_id")
        if mm_mkt is not None and not isinstance(mm_mkt, bool):
            venue_dom = _infer_lighter_domain(cfg, exchange_id=mm_tbl.get("exchange_id", 2), default_domain="core")
            legs.append((venue_dom, f"market:{_canonical_int_token(str(mm_mkt))}"))
        elif lig_tbl_mkt is not None and not isinstance(lig_tbl_mkt, bool):
            venue_dom = _infer_lighter_domain(cfg, exchange_id=lig_tbl.get("exchange_id", 2), default_domain="core")
            legs.append((venue_dom, f"market:{_canonical_int_token(str(lig_tbl_mkt))}"))
        elif top_mkt is not None and not isinstance(top_mkt, bool):
            venue_dom = _infer_lighter_domain(cfg, exchange_id=cfg.get("exchange_id"), default_domain="core")
            legs.append((venue_dom, f"market:{_canonical_int_token(str(top_mkt))}"))

    arm_entries: list[Any] = []
    raw_arms = cfg.get("arms")
    if isinstance(raw_arms, list):
        arm_entries.extend(raw_arms)
    raw_single_arm = cfg.get("arm")
    if isinstance(raw_single_arm, dict):
        arm_entries.append(raw_single_arm)
    for arm in arm_entries:
        if not isinstance(arm, dict):
            continue
        if arm.get("enabled") is False or arm.get("dry_run") is True or arm.get("live_enabled") is False:
            continue
        exch_id = _infer_arm_target_exchange_id(cfg, arm)
        if not isinstance(exch_id, int) or isinstance(exch_id, bool) or exch_id not in EXCH_ID_TO_FEEDER_SECTION:
            continue
        sec_name = EXCH_ID_TO_FEEDER_SECTION[exch_id]
        raw_sym = arm.get("symbol")
        sym_key = raw_sym.strip() if isinstance(raw_sym, str) else ""
        if sec_name == "lighter":
            venue_dom = "lighter:core"
        elif sec_name == "lighter_robinhood":
            venue_dom = "lighter:robinhood"
        else:
            venue_dom = sec_name
        merged_syms = _merged_feeder_symbols(feeder_cfg, sec_name)
        market_key: str | None = None
        if sec_name in ("lighter", "lighter_robinhood"):
            arm_mkt = arm.get("market_id")
            if arm_mkt is not None and not isinstance(arm_mkt, bool):
                market_key = f"market:{_canonical_int_token(str(arm_mkt))}"
            elif sym_key:
                mapped = str(merged_syms.get(sym_key, "")).strip()
                if mapped:
                    market_key = f"market:{_canonical_int_token(mapped)}"
        elif sym_key:
            mapped_val = merged_syms.get(sym_key)
            if mapped_val is None:
                mapped_val = merged_syms.get(sym_key.upper())
            raw_market = str(mapped_val).strip() if mapped_val is not None and str(mapped_val).strip() else sym_key
            market_key = _canonicalize_market_key(venue_dom, raw_market, feeder_cfg)
        if market_key is None and sym_key:
            market_key = sym_key.upper()
        if market_key:
            legs.append((venue_dom, market_key))

    return list(dict.fromkeys(legs))


def _resolve_venue_account_identity(venue_domain: str, env_vars: dict[str, str]) -> set[str]:
    """Return all available canonical raw account/wallet identities for HMAC fingerprinting (never logged)."""
    identities: set[str] = set()
    if venue_domain == "lighter:core":
        acct = _canonical_int_token(env_vars.get("LIGHTER_ACCOUNT_INDEX", ""))
        if acct:
            identities.add(f"lighter:core:idx:{acct}")
        l1 = env_vars.get("LIGHTER_L1_ADDRESS", "").strip().lower()
        if l1:
            identities.add(f"lighter:core:l1:{l1}")
        return identities
    if venue_domain == "lighter:robinhood":
        acct = (
            _canonical_int_token(env_vars.get("LIGHTER_RH_ACCOUNT_INDEX", ""))
            or _canonical_int_token(env_vars.get("LIGHTER_ACCOUNT_INDEX", ""))
        )
        if acct:
            identities.add(f"lighter:robinhood:idx:{acct}")
        l1 = (
            env_vars.get("LIGHTER_RH_L1_ADDRESS", "").strip().lower()
            or env_vars.get("LIGHTER_L1_ADDRESS", "").strip().lower()
        )
        if l1:
            identities.add(f"lighter:robinhood:l1:{l1}")
        return identities
    if venue_domain == "arcus":
        addr = env_vars.get("ARCUS_ACCOUNT_ADDRESS", "").strip().lower()
        if addr:
            idx = _canonical_int_token(env_vars.get("ARCUS_ACCOUNT_INDEX", "")) or "0"
            identities.add(f"arcus:{addr}:{idx}")
        return identities
    if venue_domain in ("hyperliquid", "tradexyz", "entropy"):
        acct = (
            env_vars.get("HYPERLIQUID_VAULT_ADDRESS", "").strip().lower()
            or env_vars.get("HYPERLIQUID_ACCOUNT_ADDRESS", "").strip().lower()
            or env_vars.get("ALEPH_MONITOR_HL_ADDRESS", "").strip().lower()
        )
        if acct:
            identities.add(f"{venue_domain}:acct:{acct}")
        agent_raw = env_vars.get("HYPERLIQUID_AGENT_PRIVATE_KEY", "").strip().lower()
        if agent_raw:
            agent_norm = agent_raw[2:] if agent_raw.startswith("0x") else agent_raw
            identities.add(f"{venue_domain}:agent:{agent_norm}")
        master_raw = env_vars.get("HYPERLIQUID_PRIVATE_KEY", "").strip().lower()
        if master_raw:
            master_norm = master_raw[2:] if master_raw.startswith("0x") else master_raw
            identities.add(f"{venue_domain}:master:{master_norm}")
        return identities
    if venue_domain == "bulk":
        pubkey = (
            env_vars.get("BULK_ACCOUNT_PUBKEY", "").strip()
            or env_vars.get("BULK_PUBKEY", "").strip()
            or env_vars.get("ALEPH_MONITOR_BULK_PUBKEY", "").strip()
        )
        if pubkey:
            identities.add(f"bulk:pubkey:{pubkey}")
        priv = (
            env_vars.get("BULK_PRIVATE_KEY", "").strip()
            or env_vars.get("BULK_API_PRIVATE_KEY", "").strip()
            or env_vars.get("BULK_SIGNER_PRIVATE_KEY", "").strip()
        )
        if priv:
            identities.add(f"bulk:signer:{priv}")
        return identities
    return identities


def check_cross_runner_stp(
    target_tomls: list[Path],
    cfgs: dict[Path, dict[str, Any]],
    services_by_toml: dict[Path, dict[str, Any]],
    feeder_cfg: dict[str, Any] | None = None,
    *,
    units_by_toml: dict[Path, list[dict[str, Any]]] | None = None,
) -> list[dict[str, Any]]:
    """Detect enabled live runners targeting the same (venue/domain, market) on the same account."""
    violations: list[dict[str, Any]] = []
    run_salt = secrets.token_bytes(16)
    seen: dict[tuple[str, str, str], str] = {}

    for toml_path in target_tomls:
        cfg = cfgs[toml_path]
        if not _is_live_strategy_cfg(cfg):
            continue
        norm_toml = toml_path.resolve(strict=False)
        if units_by_toml is not None:
            unit_infos = units_by_toml.get(norm_toml, [])
        else:
            single = services_by_toml.get(norm_toml)
            unit_infos = [single] if single is not None else []
        live_unit_infos = [u for u in unit_infos if not _is_non_live_shadow_service(u)]
        if unit_infos and not live_unit_infos:
            continue
        unique_units = sorted({u["unit"] for u in live_unit_infos})
        if len(unique_units) > 1:
            violations.append({
                "check": "cross_runner_stp",
                "code": "duplicate_systemd_units_for_live_toml",
                "file": toml_path.name,
                "units": unique_units,
            })

        legs = _extract_stp_legs(cfg, feeder_cfg)
        if not legs:
            continue

        svc_candidates: list[dict[str, Any] | None] = list(live_unit_infos) if live_unit_infos else [None]
        for svc_info in svc_candidates:
            env_vars = _resolve_env_for_toml(toml_path, svc_info)
            if not env_vars:
                if svc_info is not None:
                    violations.append({
                        "check": "cross_runner_stp",
                        "code": "unresolved_stp_env",
                        "file": toml_path.name,
                        "unit": svc_info["unit"],
                    })
                continue
            for venue_domain, market_key in legs:
                raw_identities = _resolve_venue_account_identity(venue_domain, env_vars)
                if not raw_identities:
                    if svc_info is not None:
                        violations.append({
                            "check": "cross_runner_stp",
                            "code": "unresolved_stp_account_identity",
                            "file": toml_path.name,
                            "unit": svc_info["unit"],
                            "venue": venue_domain,
                            "market": market_key,
                        })
                    continue
                emitted_peers: set[str] = set()
                for raw_identity in sorted(raw_identities):
                    acct_digest = hmac.new(run_salt, raw_identity.encode("utf-8"), hashlib.sha256).hexdigest()
                    key = (venue_domain, market_key, acct_digest)
                    if key in seen:
                        peer = seen[key]
                        if peer != toml_path.name and peer not in emitted_peers:
                            emitted_peers.add(peer)
                            violations.append({
                                "check": "cross_runner_stp",
                                "code": "cross_runner_stp_overlap",
                                "files": [peer, toml_path.name],
                                "venue": venue_domain,
                                "market": market_key,
                                "account_ref": f"hmac:{acct_digest[:8]}",
                            })
                    else:
                        seen[key] = toml_path.name
    return violations


_RWA_PAIR_BASIS_VENUES = frozenset({
    "trade_xyz",
    "tradexyz",
    "xyz",
    "hyperliquid:xyz",
    "arcus",
    "entropy",
    "io",
    "hyperliquid:io",
    "lighter_robinhood",
    "lighter_rh",
    "lighter:robinhood",
})


def _leg_is_rwa(venue: Any, asset_class: Any) -> bool:
    ac = str(asset_class or "").strip().lower()
    if ac == "crypto":
        return False
    if ac == "equity":
        return True
    v = str(venue or "").strip().lower()
    return v in _RWA_PAIR_BASIS_VENUES


def check_advisory_warnings(
    etc_dir: Path,
    target_tomls: list[Path],
    cfgs: dict[Path, dict[str, Any]],
) -> list[dict[str, Any]]:
    """Emit non-blocking advisory warnings without ever printing secret URLs."""
    warnings: list[dict[str, Any]] = []
    monitor_env = etc_dir / "monitor.env"
    webhook_set = False
    if monitor_env.is_file():
        parsed_mon = _parse_dotenv(monitor_env)
        webhook_set = bool(parsed_mon.get("ALEPH_MONITOR_ALERT_WEBHOOK", "").strip())
    if not webhook_set:
        warnings.append({
            "check": "monitor_alerts",
            "code": "monitor_webhook_unset",
            "file": monitor_env.name,
        })

    for toml_path in target_tomls:
        cfg = cfgs[toml_path]
        base_tbl = _as_dict(cfg, "base")
        raw_pairs = cfg.get("pairs")
        raw_symbols = cfg.get("symbols")
        top_pri = _as_dict(cfg, "primary")
        top_hdg = _as_dict(cfg, "hedge")

        if base_tbl and isinstance(raw_pairs, list) and raw_pairs:
            # Multi-symbol `pair_basis_portfolio.toml` (`[base]` + `[[pairs]]`).
            base_pri = _as_dict(base_tbl, "primary")
            base_hdg = _as_dict(base_tbl, "hedge")
            base_sb_enabled = bool(_get_nested(base_tbl, ("session_bands", "enabled")))
            disabled_pairs: list[str] = []
            for idx, slot in enumerate(raw_pairs):
                if not isinstance(slot, dict):
                    continue
                p_venue = (
                    slot.get("primary_venue")
                    or _get_nested(slot, ("primary", "venue"))
                    or base_pri.get("venue")
                )
                h_venue = (
                    slot.get("hedge_venue")
                    or _get_nested(slot, ("hedge", "venue"))
                    or base_hdg.get("venue")
                )
                p_ac = (
                    slot.get("primary_asset_class")
                    or _get_nested(slot, ("primary", "asset_class"))
                    or slot.get("asset_class")
                    or base_pri.get("asset_class")
                )
                h_ac = (
                    slot.get("hedge_asset_class")
                    or _get_nested(slot, ("hedge", "asset_class"))
                    or slot.get("asset_class")
                    or base_hdg.get("asset_class")
                )
                if not (_leg_is_rwa(p_venue, p_ac) or _leg_is_rwa(h_venue, h_ac)):
                    continue
                if isinstance(slot.get("session_bands"), dict):
                    slot_sb_enabled = bool(slot["session_bands"].get("enabled"))
                else:
                    slot_sb_enabled = base_sb_enabled
                if not slot_sb_enabled:
                    pair_label = str(slot.get("pair_id") or f"slot_{idx}")
                    disabled_pairs.append(pair_label)
            if disabled_pairs:
                warnings.append({
                    "check": "session_bands",
                    "code": "session_bands_disabled_for_rwa",
                    "file": toml_path.name,
                    "disabled_pair_ids": disabled_pairs,
                    "disabled_count": len(disabled_pairs),
                })
        elif base_tbl and isinstance(raw_symbols, list) and raw_symbols:
            # Legacy multi-symbol `arcus_xyz_portfolio` TOML (`[base]` + `[[symbols]]`).
            if str(base_tbl.get("hl_dex") or "").lower() in ("xyz", "arcus") and not bool(
                _get_nested(base_tbl, ("session_bands", "enabled"))
            ):
                warnings.append({
                    "check": "session_bands",
                    "code": "session_bands_disabled_for_rwa",
                    "file": toml_path.name,
                })
        elif top_pri and top_hdg:
            # Single-pair `pair_basis.toml` (`[primary]` + `[hedge]`).
            if (
                _leg_is_rwa(top_pri.get("venue"), top_pri.get("asset_class"))
                or _leg_is_rwa(top_hdg.get("venue"), top_hdg.get("asset_class"))
            ) and not bool(_get_nested(cfg, ("session_bands", "enabled"))):
                warnings.append({
                    "check": "session_bands",
                    "code": "session_bands_disabled_for_rwa",
                    "file": toml_path.name,
                })
        elif str(cfg.get("hl_dex") or "").lower() in ("xyz", "arcus") and not bool(
            _get_nested(cfg, ("session_bands", "enabled"))
        ):
            warnings.append({
                "check": "session_bands",
                "code": "session_bands_disabled_for_rwa",
                "file": toml_path.name,
            })
    return warnings


_MANAGED_SERVICE_GLOBS = ("aleph-tx-*.service", "aleph-perp-capture-*.service")


def _iter_managed_service_paths(systemd_dir: Path) -> list[Path]:
    found = {
        unit.name: unit
        for pattern in _MANAGED_SERVICE_GLOBS
        for unit in systemd_dir.glob(pattern)
    }
    return [found[name] for name in sorted(found)]


def _service_for_preflight(
    path: Path, systemd_dir: Path, violations: list[dict[str, Any]]
) -> tuple[str, dict[str, Any] | None]:
    if path.is_symlink():
        if path.resolve(strict=False) == Path("/dev/null"):
            return "dormant", None
        if not path.exists():
            violations.append({
                "check": "systemd_alignment",
                "code": "broken_systemd_unit_symlink",
                "unit": path.name,
            })
            return "invalid", None
    if not path.is_file():
        return "invalid", None
    if not path.stat().st_size:
        return "dormant", None
    info = parse_systemd_service(path, dropins_root=systemd_dir)
    conditions = info["condition_paths"]
    if conditions and all(not Path(p).resolve(strict=False).exists() for p in conditions):
        return "dormant", None
    return "active", info


def check_release_unit_plan(
    release_dir: Path, systemd_dir: Path, restore: list[str], remove: list[str], retain: list[Path]
) -> list[dict[str, Any]]:
    """Overlay planned templates on retained host units, including host drop-ins."""
    if not systemd_dir.is_dir():
        raise ValueError("missing systemd directory")
    effective = {unit.name: unit for unit in _iter_managed_service_paths(systemd_dir)}
    for name in remove:
        effective.pop(name, None)
    if any(Path(name).name != name for name in restore):
        raise ValueError("invalid archived service name")
    for path in [*retain, *(release_dir / "systemd" / name for name in restore)]:
        if path.name.endswith(".service"):
            if not path.is_file() or path.is_symlink() or not path.stat().st_size:
                raise ValueError("invalid archived service")
            effective[path.name] = path
    violations: list[dict[str, Any]] = []
    for _, unit in sorted(effective.items()):
        _, service = _service_for_preflight(unit, systemd_dir, violations)
        if service is not None:
            violations.extend(check_release_executables(service, release_dir))
    return violations


def run_preflight_node(
    *,
    etc_dir: Path,
    systemd_dir: Path | None = None,
    feeder_toml: Path | None = None,
    service_user: str | None = None,
    var_lib_root: Path = Path("/var/lib"),
    release_dir: Path | None = None,
    cpu_count: int | None = None,
) -> dict[str, Any]:
    """Run all node-wide preflight checks and return a redacted report dict."""
    violations: list[dict[str, Any]] = []

    env_files = sorted(p for p in etc_dir.glob("*.env") if not _is_backup_or_ignored(p))
    violations.extend(check_key_slots(env_files))

    feeder_path = feeder_toml or (etc_dir / "feeder.toml")
    feeder_cfg: dict[str, Any] = {}
    if feeder_path.is_file():
        with feeder_path.open("rb") as fh:
            feeder_cfg = tomllib.load(fh)
    else:
        violations.append({
            "check": "feeder_alignment",
            "code": "missing_feeder_toml",
            "file": feeder_path.name,
        })

    services_by_toml: dict[Path, dict[str, Any]] = {}
    units_by_toml: dict[Path, list[dict[str, Any]]] = {}
    scanned_units: list[str] = []
    dormant_units: list[str] = []
    if systemd_dir is not None and systemd_dir.is_dir():
        for unit_path in _iter_managed_service_paths(systemd_dir):
            state, info = _service_for_preflight(unit_path, systemd_dir, violations)
            if info is None:
                if state == "dormant":
                    dormant_units.append(unit_path.name)
                continue
            violations.extend(check_account_locks(info, var_lib_root))
            violations.extend(check_cpu_affinity(info, cpu_count))
            violations.extend(check_release_executables(info, release_dir))
            if info["toml_refs"]:
                scanned_units.append(unit_path.name)
            for ref in info["toml_refs"]:
                norm_ref = Path(ref).resolve(strict=False)
                services_by_toml.setdefault(norm_ref, info)
                units_by_toml.setdefault(norm_ref, []).append(info)
                if not norm_ref.is_file():
                    violations.append({
                        "check": "systemd_alignment",
                        "code": "missing_strategy_toml",
                        "unit": unit_path.name,
                        "file": Path(ref).name,
                    })

    feeder_res = feeder_path.resolve(strict=False)
    toml_files = sorted(
        p
        for p in etc_dir.glob("*.toml")
        if p.resolve(strict=False) != feeder_res and not _is_backup_or_ignored(p)
    )
    active_tomls = [p for p in toml_files if p.resolve(strict=False) in services_by_toml]
    target_tomls = active_tomls if active_tomls else toml_files

    parsed_cfgs: dict[Path, dict[str, Any]] = {}
    for toml_path in target_tomls:
        with toml_path.open("rb") as fh:
            cfg = tomllib.load(fh)
        parsed_cfgs[toml_path] = cfg
        violations.extend(check_mode_coherence(toml_path, cfg))
        if feeder_cfg:
            violations.extend(check_feeder_alignment(toml_path, cfg, feeder_cfg))
        norm_toml = toml_path.resolve(strict=False)
        toml_units = units_by_toml.get(norm_toml)
        if toml_units:
            for svc_info in toml_units:
                violations.extend(
                    check_writable_paths(
                        toml_path,
                        cfg,
                        svc_info,
                        service_user=service_user,
                        var_lib_root=var_lib_root,
                    )
                )
        else:
            violations.extend(
                check_writable_paths(
                    toml_path,
                    cfg,
                    None,
                    service_user=service_user,
                    var_lib_root=var_lib_root,
                )
            )

    violations.extend(
        check_cross_runner_stp(
            target_tomls,
            parsed_cfgs,
            services_by_toml,
            feeder_cfg,
            units_by_toml=units_by_toml,
        )
    )
    warnings = check_advisory_warnings(etc_dir, target_tomls, parsed_cfgs)

    return {
        "schema": "alephtx_preflight_node_v1",
        "passed": len(violations) == 0,
        "violation_count": len(violations),
        "warning_count": len(warnings),
        "scanned": {
            "env_files": [p.name for p in env_files if p.name != "monitor.env"],
            "strategy_tomls": [p.name for p in target_tomls],
            "systemd_units": scanned_units,
            "dormant_units": dormant_units,
        },
        "violations": violations,
        "warnings": warnings,
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="AlephTX cross-process Oasis node preflight auditor (ARCH-05)")
    ap.add_argument("--etc-dir", type=Path, default=Path("/etc/aleph-tx"))
    ap.add_argument("--systemd-dir", type=Path, default=Path("/etc/systemd/system"))
    ap.add_argument("--feeder-toml", type=Path, default=None)
    ap.add_argument("--service-user", default=None)
    ap.add_argument("--release-dir", type=Path, default=None)
    ap.add_argument("--cpu-count", type=int, default=os.cpu_count())
    ap.add_argument("--check", action="store_true", help="Accepted for explicit read-only invocation parity")
    ap.add_argument("--check-release-units", action="store_true")
    ap.add_argument("--restore-unit", action="append", default=[])
    ap.add_argument("--remove-unit", action="append", default=[])
    ap.add_argument("--retain-template", type=Path, action="append", default=[])
    args = ap.parse_args(argv)
    if args.check_release_units:
        if args.release_dir is None or args.check:
            ap.error("--check-release-units requires --release-dir and cannot replace --check")
        try:
            findings = check_release_unit_plan(
                args.release_dir, args.systemd_dir, args.restore_unit, args.remove_unit, args.retain_template
            )
        except (OSError, RuntimeError, ValueError):
            print("invalid_release_unit_plan", file=sys.stderr)
            return 1
        for finding in findings:
            print(finding["code"], finding["unit"], finding.get("path", ""), file=sys.stderr)
        return int(bool(findings))

    report = run_preflight_node(
        etc_dir=args.etc_dir,
        systemd_dir=args.systemd_dir,
        feeder_toml=args.feeder_toml,
        service_user=args.service_user,
        release_dir=args.release_dir,
        cpu_count=args.cpu_count,
    )
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
