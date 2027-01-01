"""Read closed Pair Basis journals and an optional failed-stop archive separately.

Journal categories are unverified claims. Neither a shared count nor a
wall-clock timestamp identifies the runner that sent a particular AE41.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import tomllib
from collections import Counter, defaultdict
from fractions import Fraction
from pathlib import Path

if __package__:
    from . import pair_basis_e4_fence as fence
    from . import pair_basis_e4_watch as watch
    from .pair_basis_evidence import HEX64, _unique, amount, canonical, digest, natural, require
    from .pair_basis_journal import LEGS, ORDER, journal_event, read_journal
else:
    import pair_basis_e4_fence as fence
    import pair_basis_e4_watch as watch
    from pair_basis_evidence import HEX64, _unique, amount, canonical, digest, natural, require
    from pair_basis_journal import LEGS, ORDER, journal_event, read_journal

HL = {"hyperliquid", "entropy", "trade_xyz"}
TAGS = ("unchanged", "changed", "imbalanced", "unknown")
MARKER = "arcus_fenced_pair_"
CANCEL = "primary_cancel_failed:shutdown leg omitted from sweep "
ACCOUNT = "primary_account_query_failed:shutdown leg omitted from sweep"
ERRORS = (ValueError, TypeError, AttributeError, LookupError, ArithmeticError, RecursionError, OSError)


def _tail(blob: bytes, name: str) -> list[dict]:
    """Never look back for a more convenient result after recovery or restart."""
    epoch, closed, rows = 0, True, []
    for line in blob.splitlines():
        require(0 < len(line) <= watch.LIMIT)
        row = json.loads(line, object_pairs_hook=_unique)
        event = journal_event(row)
        if event == "session_start":
            require(closed and epoch < natural(row["session_epoch"]) <= 65535)
            require(row["symbol"] == name and row["track"] == "track02_pair_basis_portfolio")
            epoch, closed, rows = row["session_epoch"], False, []
        elif event == "recovery_reconciled":
            require(not closed and epoch == natural(row["recovered_epoch"]))
            closed = True
        else:
            require(not closed)
            if event in ("clean_shutdown", "shutdown_unverified"):
                require(natural(row["session_epoch"]) == epoch)
                closed = event == "clean_shutdown"
            else:
                require(event in ("intent_pending_create", "intent_accepted202", "intent_terminal",
                                  "intent_cancelled_locally"))
        rows.append(row)
    require(len(rows) >= 2 and rows[-1]["event"] in ("clean_shutdown", "shutdown_unverified"))
    require(sum(r["event"] in ("clean_shutdown", "shutdown_unverified", "recovery_reconciled") for r in rows) == 1)
    return rows


def _slot(settings, pair, rows, scopes):
    slot = dict(pair_id=pair["pair_id"].strip(), journal=rows, epoch=rows[0]["session_epoch"])
    for leg in LEGS:
        venue = pair.get(leg + "_venue", settings["base"][leg]["venue"])
        require(venue in HL or (leg == "primary" and venue == "arcus"))
        slot[leg] = dict(venue=venue, market=pair[leg + "_market"].strip())
    prefix = f"{slot['primary']['venue']}_{slot['hedge']['venue']}@v1-"
    require(rows[0]["venue"].startswith(prefix) and HEX64.fullmatch(rows[0]["venue"][len(prefix):]))
    for row in rows:
        if row["event"] == "intent_pending_create":
            match = ORDER.fullmatch(row["client_id"])
            if match is None:
                raise ValueError("invalid_order")
            require(match[1] == "pb" and int(match[3], 16) == slot["epoch"])
            if match[5] == "s":
                slot["shutdown_intent"] = True
            spec = slot["primary" if match[4] == "p" else "hedge"]
            _, _, scope, market = row["kind"].split(":", 3)
            require(row["venue"] == spec["venue"] and market == spec["market"] and HEX64.fullmatch(scope))
            require(spec.setdefault("market_id", row["market_id"]) == row["market_id"])
            require(spec.setdefault("scope", scope) == scope)
            scopes[spec["venue"]].add(scope)
    return slot


def _category(reason: str) -> str | None:
    if MARKER not in reason:
        return None
    require(reason.count(MARKER) == 1)
    fields = reason.split("; ")
    tags = [tag for tag in TAGS if fields[0] == f"{CANCEL}({MARKER}{tag})"]
    require(len(tags) == 1)
    tag = tags[0]
    rest = fields[1:]
    if tag == "unknown" and rest and rest[0].startswith("hedge_cancel_failed:"):
        rest.pop(0)
    require(rest and rest.pop(0) == ACCOUNT)
    residual = False
    if rest and rest[-1].startswith("hedge_residual_position:"):
        qty = rest.pop().split(":", 1)[1]
        require(re.fullmatch(r"-?[0-9]+(?:\.[0-9]+)?", qty) and amount(qty) != 0)
        residual = True
    if tag == "unknown":
        require(all(r.startswith(("hedge_account_query_failed:", "hedge_open_orders:"))
                    or r in ("hedge_account_outside_shutdown_round", "hedge_account_non_authoritative")
                    for r in rest))
    else:
        require(not rest and (tag != "unchanged" or residual))
    return tag


def _summarize(settings, slots, scopes, check_slot=None):
    require(sum(slot["primary"]["venue"] == "arcus" for slot in slots) == 23)
    latest_start = max(natural(slot["journal"][0]["journal_ns"]) for slot in slots)
    first_finish = min(natural(slot["journal"][-1]["journal_ns"]) for slot in slots)
    require(latest_start <= first_finish)
    counts: dict[str, int] = {tag: 0 for tag in TAGS}
    unresolved = writes = unbound = clean = failed = 0
    for idx, slot in enumerate(slots):
        rows = slot["journal"]
        end = rows[-1]
        tag = None
        if end["event"] == "shutdown_unverified":
            failed += 1
            tag = _category(end["reason"])
            unresolved += natural(end["unresolved_count"], zero=True)
            if tag:
                require(slot["primary"]["venue"] == "arcus" and not end["unresolved_count"])
                require(set(end) == {"event", "session_epoch", "reason", "unresolved_count", "journal_ns"})
                require(not slot.get("shutdown_intent"))
        else:
            clean += 1
            require(set(end) == {"event", "session_epoch", "journal_ns"})
        # With no order in this session a leg has no local scope field.
        # Only try a unique observed scope for the same venue. The exact
        # ordered session binding must still be recomputed by read_journal.
        for leg in LEGS:
            spec = slot[leg]
            known = scopes[spec["venue"]]
            if "scope" not in spec and len(known) == 1:
                spec["scope"], = known
        if any("scope" not in slot[leg] for leg in LEGS):
            unbound += 1
            continue
        issues = Counter()
        intents = read_journal(slot, settings["portfolio_id"].strip(), 0, end["journal_ns"] // 1_000_000,
                               issues, set())
        require(not issues["duplicate_rows"])
        pending = sum(i.terminal is None for i in intents)
        require(pending == end.get("unresolved_count", 0))
        if check_slot is not None:
            check_slot(idx, slot, tag, [i for i in intents if i.purpose == "s"])
        for intent in intents:
            if intent.purpose == "s":
                require(latest_start <= intent.pending["journal_ns"] <= first_finish)
                if intent.terminal:
                    require(intent.terminal["journal_ns"] <= first_finish)
        writes += int(any(i.purpose == "s" for i in intents))
        if tag:
            counts[tag] += 1
    return dict(status="UNVERIFIED_JOURNAL_SUMMARY", files=len(slots), clean_markers=clean,
                failed_markers=failed, reported_unresolved=unresolved, unbound_sessions=unbound,
                sessions_with_shutdown_intent=writes, unverified_categories=counts)


def _read_set(directory: Path, settings: dict, snapshot, *, check_slot=None):
    pairs = settings["pairs"]
    require(len(pairs) == len({p["pair_id"].strip() for p in pairs}) == 38)
    slots, originals = [], {}
    scopes = defaultdict(set)
    left = watch.MAX_BYTES
    for pair in pairs:
        name = pair["pair_id"].strip()
        require(re.fullmatch(r"[a-zA-Z0-9_-]+", name))
        path = directory / f"{name}.journal.jsonl"
        key, blob = snapshot(path, left)
        require(key not in originals)
        left -= len(blob)
        originals[key] = path, len(blob), hashlib.sha256(blob).digest()
        slots.append(_slot(settings, pair, _tail(blob, name), scopes))
    summary = _summarize(settings, slots, scopes, check_slot)
    hashes = {}
    for key, (path, size, sha) in originals.items():
        current, data = snapshot(path, size)
        require(current == key and len(data) == size and hashlib.sha256(data).digest() == sha)
        hashes[path.name] = sha.hex()
    return summary, hashes


def summarize(directory: Path, portfolio: Path) -> dict:
    config = watch._snapshot(portfolio, watch.LIMIT)
    settings = tomllib.loads(config[1].decode())
    summary, _ = _read_set(directory, settings, watch._snapshot)
    require(config == watch._snapshot(portfolio, watch.LIMIT))
    return summary


def signed_omissions(directory: Path, settings: dict, snapshot, ctx: dict, cut, *, common_close_ns=None) -> dict:
    """Bind reported omissions to the exact signed stop. No balance or retry inference."""
    ms = 1_000_000
    wall = ctx["stop_wall_ns"]
    groups = defaultdict(list)
    for seq in sorted(cut.groups):
        group = cut.groups[seq]
        groups[group[0][5]].append(group)
    seen = set()
    claims = dict.fromkeys(TAGS, 0)

    def check_slot(idx, slot, tag, intents):
        seen.add(idx)
        rows = slot["journal"]
        close = natural(rows[-1]["journal_ns"])
        if common_close_ns is not None:
            require(close == common_close_ns)
        require(rows[0]["journal_ns"] <= wall and close % ms == 0)
        require(wall + cut.observed - cut.start < close <= wall + cut.closing - cut.start)
        require(close + ms <= wall + cut.end - cut.start)
        attempts = groups.get(idx, [])
        if idx == cut.parent.slot:
            # The caller independently checks every disputed attempt and acknowledgement.
            require(tag is None and rows[-1]["unresolved_count"] == 1)
            return
        if slot["primary"]["venue"] == "arcus" and not attempts:
            require(tag in TAGS and not intents and rows[-1]["event"] == "shutdown_unverified")
            claims[tag] += 1
            return
        require(tag is None and not rows[-1].get("unresolved_count"))
        for intent, group in zip(intents, attempts, strict=True):
            begin, end = group[0], group[-1]
            require(intent.leg == LEGS[begin[6]] and intent.terminal is not None and intent.reduce_only)
            require(end[1] in (5, 6) and end[7] > 0 and 0 <= end[8] <= end[7])
            require(Fraction(intent.requested) * end[8] == Fraction(intent.filled) * end[7])
            pending = natural(intent.pending["journal_ns"])
            require(pending % ms == 0 and wall // ms <= pending // ms <= (wall + begin[3] - cut.start) // ms)
            require(wall + end[0] - cut.start < close)

    summary, hashes = _read_set(directory, settings, snapshot, check_slot=check_slot)
    require(not summary["unbound_sessions"] and seen == set(range(38)))
    require(digest(hashes) == ctx["journals_sha256"])
    name = settings["pairs"][cut.parent.slot]["pair_id"]
    require(hashes[f"{name}.journal.jsonl"] == ctx["journal_sha256"])
    require(sum(claims.values()) == cut.report["other_arcus_slots_blocked"])
    return claims


def review(directory: Path, portfolio: Path, archive: Path | None = None) -> dict:
    result: dict[str, object] = {
        "schema": "pair_basis_e4_residual_v1", "status": "INCOMPLETE_EVIDENCE", "live_authorized": False,
        "provenance_verified": False, "flat_verified": False, "sources_linked": False,
    }
    try:
        result["journals"] = summarize(directory, portfolio)
    except ERRORS:
        result["journals"] = dict(status="unavailable")
    if archive is not None:
        try:
            require(not re.search(r"(?i)w4[1-3]|sealed|holdout", str(archive)))
            result["receiver_prefix"] = fence.review(archive)
        except ERRORS:
            result["receiver_prefix"] = dict(status="unavailable")
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--journal-dir", type=Path, required=True)
    parser.add_argument("--portfolio", type=Path, required=True)
    parser.add_argument("--archive", type=Path)
    args = parser.parse_args()
    result = review(args.journal_dir, args.portfolio, args.archive)
    print(canonical(result))
    return 2 if any(result[key]["status"] == "unavailable" for key in ("journals", "receiver_prefix")
                    if key in result) else 1


if __name__ == "__main__":
    raise SystemExit(main())
