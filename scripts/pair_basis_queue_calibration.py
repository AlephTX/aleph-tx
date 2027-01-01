"""Aggregate private Pair Basis intents in place. No file discovery, network or identifiers in reports.

The dispatch journal records local intent and supervision clocks. It cannot
establish exchange FIFO entry, effective cancellation or a complete public tape.
Journal-only reports therefore never authorize fitting, even with many fills.
"""

from __future__ import annotations

import json
import math
import re
import sys
from collections import Counter
from decimal import Decimal, InvalidOperation, localcontext
from typing import TypedDict

_ID = re.compile(r"pb-[a-f0-9]{16}([a-f0-9]{4})([ph])([ehxpus])([a-f0-9]{10})")
_ARMS = ("post_only_exit", "ioc_exit", "other_ioc", "unknown")
_PHASES = ("calibration", "holdout")
_MILLION = 1_000_000


class _MakerEvidence(TypedDict):
    attempts: int
    first_local_blocker: dict[str, int]
    remaining_orders_needing_proof: dict[str, int]


class _JournalAudit(TypedDict):
    schema: str
    status: str
    live_authorized: bool
    fitted: bool
    files: int
    errors: dict[str, int]
    gaps: list[str]
    maker_evidence: dict[str, _MakerEvidence]
    phases: dict[str, dict[str, dict[str, int | list[int] | None]]]


class _BaselinePhase(TypedDict):
    n: int
    full: int
    partial: int
    zero: int
    unconfirmed: int
    any_fill_rate: float | None
    wilson95: list[float] | None


class _BaselineReport(TypedDict):
    schema: str
    status: str
    cohort: str
    target: str
    interval_assumption: str
    queue_fitted: bool
    live_authorized: bool
    gaps: list[str]
    phases: dict[str, _BaselinePhase]
    validation: dict[str, float] | None


class _SlotSensitivity(TypedDict):
    slots: int
    ranges: dict[str, list[float]]
    error_sign_can_flip: bool
    queue_fitted: bool
    live_authorized: bool


class _FrozenPhase(TypedDict):
    attempts: int
    resting_ack: int
    evaluated: int
    days: int
    score: dict[str, int] | None


class _FrozenReport(TypedDict):
    schema: str
    origin: str
    model: str
    status: str
    fitted: bool
    live_authorized: bool
    provenance_verified: bool
    gaps: list[str]
    phases: dict[str, _FrozenPhase]


def _check(value):
    if not value:
        raise ValueError("invalid_evidence")


def _int(value):
    _check(type(value) is int and 0 < value < 2**64)
    return value


def _decimal(value):
    _check(type(value) in (int, str) and re.fullmatch(r"[0-9]{1,40}(?:\.[0-9]{1,40})?", str(value)))
    return Decimal(value)


def _unique(pairs):
    result = dict(pairs)
    _check(len(result) == len(pairs))
    return result


def _route(row, epoch):
    match = _ID.fullmatch(row["client_id"])
    if match is None:
        raise ValueError("invalid_evidence")
    _check(int(match[1], 16) == epoch and int(match[4], 16) > 0)
    purpose = match[3]
    kind, tif, scope, market = row["kind"].split(":", 3)
    _check(scope and market and row["side"] in ("buy", "sell") and _decimal(row["price"]) > 0)
    _check(kind in ("basis", "reduce_only") and (purpose == "h" or (kind == "basis") == (purpose == "e")))
    _check(tif == ("post_only" if purpose == "p" else "ioc"))
    return {"p": "post_only_exit", "x": "ioc_exit"}.get(purpose, "other_ioc")


def _outcome(row, qty):
    filled = _decimal(row["filled_qty"])
    outcome = "full" if filled == qty else "zero" if not filled else "partial"
    _check(
        filled <= qty and row["status"] == {"full": "filled", "zero": "rejected", "partial": "partial_fill"}[outcome]
    )
    return outcome


def _maker_bucket(order, outcome):
    """Necessary local conditions only, in the same clock units as the four-stream join."""
    if order.get("repeated_ack"):
        return "repeated_ack"
    if outcome in ("conflict", "unresolved", "local_cancel"):
        return outcome
    if order["ns"] % _MILLION or order["last_ns"] % _MILLION:
        return "non_ms_journal_clock"
    if order.get("price_conflict"):
        return "maker_price_conflict"
    if not order["resting"]:
        if order.get("uncertain"):
            return "uncertain_ack"
        return "needs_rejection" if outcome == "zero" else "fill_without_resting_ack"
    if not order["terminal_oid"]:
        return "missing_terminal_order_id"
    # There must be room for intent_ms < arrival_ms < terminal_ms <= local_terminal_ms.
    if order["last_ns"] - order["ns"] < 2 * _MILLION:
        return "no_admission_interval"
    return "needs_" + outcome


def _maker_evidence(buckets: Counter) -> _MakerEvidence:
    """Count orders, never inferred execution fragments. Proof requirements can overlap."""
    rejected, zero, partial, full = (buckets["needs_" + k] for k in ("rejection", "zero", "partial", "full"))
    resting = zero + partial + full
    return _MakerEvidence(
        attempts=sum(buckets.values()),
        first_local_blocker={k: v for k, v in buckets.items() if not k.startswith("needs_")},
        remaining_orders_needing_proof=dict(
            dispatch_and_terminal=resting + rejected,
            native_rejection=rejected,
            entry_depth_and_prints=resting,
            private_fills_and_public_matches=partial + full,
            effective_cancellation=zero + partial,
        ),
    )


def _read_file(lines, bounds, counts, errors, slots, evidence):
    start, split, end = bounds
    orders = {}
    owners = {}
    prior_cids = set()
    epoch = symbol = None
    closed = False
    for line in lines:
        order = None
        try:
            row = line if isinstance(line, dict) else json.loads(line, object_pairs_hook=_unique)
            ns = _int(row["journal_ns"])
            event = row["event"]
            if ns >= end:
                continue
            if event == "session_start":
                epoch = _int(row["session_epoch"])
                closed = False
                _check(row["track"] == "track02_pair_basis_portfolio")
                _check(isinstance(row["symbol"], str) and row["symbol"] and symbol in (None, row["symbol"]))
                symbol = row["symbol"]
                continue
            if ns < start:
                if event == "intent_pending_create":
                    cid = row.get("client_id")
                    if isinstance(cid, str) and 0 < len(cid) <= 256:
                        prior_cids.add(cid)
                elif event == "clean_shutdown" and row.get("session_epoch") == epoch:
                    closed = True
                continue
            if event in ("recovery_reconciled", "shutdown_unverified"):
                errors["recovery_or_unclean_shutdown"] += 1
                continue
            if event == "clean_shutdown":
                _check(row["session_epoch"] == epoch and not closed)
                closed = True
                continue
            _check(not closed)
            cid = row["client_id"]
            _check(isinstance(cid, str) and 0 < len(cid) <= 256)
            order = orders.get(cid)
            if event == "intent_pending_create":
                if order is not None or cid in prior_cids:
                    errors["duplicate_pending"] += 1
                    if order is not None:
                        order["invalid"] = True
                    continue
                order = orders[cid] = dict(
                    ns=ns,
                    last_ns=ns,
                    epoch=epoch,
                    route="unknown",
                    outcome=None,
                    resting=False,
                    invalid=False,
                    oid=None,
                )
                order["route"] = _route(row, epoch)
                if order["route"] == "post_only_exit":
                    order["price"] = _decimal(row["price"])
                order["qty"] = _decimal(row["qty"])
                _check(order["qty"] > 0)
                continue
            if order is None:
                if cid in prior_cids:
                    continue
                errors["unmatched_response"] += 1
                continue
            # Never resolve a training label with a holdout observation.
            if order["ns"] < split <= ns:
                continue
            _check(ns >= order["last_ns"] and epoch == order["epoch"] and not order["outcome"])
            order["last_ns"] = ns
            oid = row.get("order_id")
            maker = order["route"] == "post_only_exit"
            if maker and event == "intent_accepted202" and order["oid"] is not None:
                # An uncertain observation followed by a resting one cannot
                # be condensed to a single unambiguous admission.
                errors["repeated_maker_ack"] += 1
                order["repeated_ack"] = order["invalid"] = True
                continue
            if oid is not None:
                _check(isinstance(oid, str) and oid and order["oid"] in (None, oid))
                if maker:
                    _check(oid.strip() == oid and len(oid) <= 256)
                role = _ID.fullmatch(cid)
                _check(role and owners.setdefault((epoch, role[2], oid), cid) == cid)
                order["oid"] = oid
            if event == "intent_accepted202":
                _check(oid and row["status"] in ("resting", "uncertain"))
                _check(row["status"] != "resting" or order["route"] == "post_only_exit")
                order["uncertain"] = row["status"] == "uncertain"
                order["resting"] |= row["status"] == "resting"
            elif event == "intent_terminal":
                order["outcome"] = _outcome(row, order["qty"])
                order["same_stamp"] = ns == order["ns"]
                if maker:
                    order["terminal_oid"] = oid is not None
                    if row.get("avg_price") is not None:
                        order["price_conflict"] = _decimal(row["avg_price"]) != order["price"]
            elif event == "intent_cancelled_locally":
                _check(order["oid"] is None)
                order["outcome"] = "local_cancel"
            else:
                _check(False)
        except (KeyError, TypeError, ValueError, AttributeError, InvalidOperation, RecursionError):
            errors["invalid_record"] += 1
            if order is not None:
                order["invalid"] = True
    if not symbol or symbol in slots:
        errors["missing_or_duplicate_slot"] += 1
    slots.add(symbol)
    for order in orders.values():
        phase = _PHASES[int(order["ns"] >= split)]
        stats = counts[phase][order["route"]]
        outcome = "conflict" if order["invalid"] else order["outcome"] or "unresolved"
        if order["route"] == "post_only_exit":
            evidence[phase][_maker_bucket(order, outcome)] += 1
        stats["attempts"] += 1
        stats[outcome] += 1
        if order.get("same_stamp"):
            stats["terminal_at_intent_clock"] += 1
        if order["resting"]:
            stats["resting_ack"] += 1
            stats["resting_" + outcome] += 1


def _rates(stats) -> dict[str, int | list[int] | None]:
    result: dict[str, int | list[int] | None] = dict(
        stats, attempts=stats["attempts"], resting_ack=stats["resting_ack"]
    )
    for prefix, total in (("", stats["attempts"]), ("resting_", stats["resting_ack"])):
        hits = stats[prefix + "full"] + stats[prefix + "partial"]
        unknown = total - hits - stats[prefix + "zero"]
        # Bounds keep censored, conflicting and locally cancelled intents in
        # the denominator. A point estimate on resolved winners is misleading.
        result[prefix + "any_fill_bp_bounds"] = (
            [hits * 10_000 // total, ((hits + unknown) * 10_000 + total - 1) // total] if total else None
        )
    return result


def audit_journals(journals, *, start_ms, split_ms, end_ms, expected_files=38) -> _JournalAudit:
    """One iterable of JSON lines per main slot journal; UTC millisecond half-open windows."""
    return _audit(journals, start_ms, split_ms, end_ms, expected_files, None)


def _audit(journals, start_ms, split_ms, end_ms, expected_files, contributions) -> _JournalAudit:
    _check(_int(start_ms) < _int(split_ms) < _int(end_ms) and _int(expected_files))
    bounds = tuple(t * _MILLION for t in (start_ms, split_ms, end_ms))
    counts = {phase: {route: Counter() for route in _ARMS} for phase in _PHASES}
    evidence = {phase: Counter() for phase in _PHASES}
    errors = Counter()
    slots = set()
    files = 0
    try:
        for lines in journals:
            files += 1
            if contributions is None or files > expected_files:
                _read_file(lines, bounds, counts, errors, slots, evidence)
                continue
            local = {phase: {route: Counter() for route in _ARMS} for phase in _PHASES}
            _read_file(lines, bounds, local, errors, slots, evidence)
            for phase in _PHASES:
                for route in _ARMS:
                    counts[phase][route].update(local[phase][route])
            contributions.append(tuple(local[phase]["post_only_exit"] for phase in _PHASES))
    except OSError:
        errors["unreadable_input"] += 1
    if files != expected_files or len(slots) != expected_files:
        errors["roster_mismatch"] += 1
    return _JournalAudit(
        schema="pair_basis_queue_journal_audit_v1",
        status="INCOMPLETE_EVIDENCE",
        live_authorized=False,
        fitted=False,
        files=files,
        errors=dict(errors),
        maker_evidence={phase: _maker_evidence(buckets) for phase, buckets in evidence.items()},
        gaps=["unverified_submission_coverage", "missing_exchange_queue_clocks", "missing_joined_books_and_prints"],
        phases={p: {r: _rates(stats) for r, stats in subset.items()} for p, subset in counts.items()},
    )


def _wilson(hits: int, n: int) -> list[float] | None:
    """Descriptive two-sided 95% Wilson score interval under the binomial assumption."""
    if not n:
        return None
    z = 1.959963984540054
    p = hits / n
    center = (hits + z * z / 2) / (n + z * z)
    radius = z * math.sqrt(n * p * (1 - p) + z * z / 4) / (n + z * z)
    return [round(max(0, center - radius), 8), round(min(1, center + radius), 8)]


def _baseline_score(train_hits: int, train_n: int, hits: int, n: int) -> dict[str, float]:
    p = train_hits / train_n
    observed = hits / n
    return dict(
        frozen_probability=round(p, 8),
        observed_probability=round(observed, 8),
        prediction_minus_observed_bp=round((p - observed) * 10_000, 4),
        brier=round((hits * (1 - p) ** 2 + (n - hits) * p**2) / n, 8),
    )


def audit_slot_sensitivity(
    journals, *, start_ms, split_ms, end_ms, expected_files=38
) -> tuple[_JournalAudit, _BaselineReport, _SlotSensitivity | None]:
    """Leave each slot out of BOTH windows. Never publish individual contributions."""
    contributions = []
    audit = _audit(journals, start_ms, split_ms, end_ms, expected_files, contributions)
    base = journal_baseline(audit)
    if base["gaps"]:
        return audit, base, None
    scores = []
    directions = []
    for slot in contributions:
        totals = []
        for phase, local in zip(_PHASES, slot, strict=True):
            full = base["phases"][phase]
            n = full["n"] - local["resting_ack"]
            if n <= 0:
                return audit, base, None
            hits = n - (full["zero"] - local["resting_zero"])
            totals.extend((hits, n))
        train_hits, train_n, test_hits, test_n = totals
        scores.append(_baseline_score(train_hits, train_n, test_hits, test_n))
        # Cross products preserve the error sign even for tiny differences.
        directions.append(train_hits * test_n - test_hits * train_n)
    bounds = {k: [min(s[k] for s in scores), max(s[k] for s in scores)] for k in scores[0]}
    return (
        audit,
        base,
        _SlotSensitivity(
            slots=len(scores),
            ranges=bounds,
            error_sign_can_flip=min(directions) < 0 < max(directions),
            queue_fitted=False,
            live_authorized=False,
        ),
    )


def journal_baseline(audit) -> _BaselineReport:
    """Freeze the calibration-window frequency of any fill given a resting PostOnly ACK.

    The held-out Brier score is the mean squared error on individual binary
    outcomes. Partial fills count as one hit. Correlated orders may make
    binomial intervals too narrow. No queue depth or latency is estimated.
    """
    _check(audit["schema"] == "pair_basis_queue_journal_audit_v1")
    gaps = set()
    if audit["errors"] != {}:
        gaps.add("journal_integrity")
    phases: dict[str, _BaselinePhase] = {}
    for phase in _PHASES:
        arms = audit["phases"][phase]
        for route in _ARMS:
            stats = Counter(arms[route])
            categories = ("full", "partial", "zero", "local_cancel", "conflict", "unresolved")
            for prefix, total in (("", "attempts"), ("resting_", "resting_ack")):
                keys = [prefix + k for k in categories]
                _check(all(type(stats[k]) is int and 0 <= stats[k] < 2**64 for k in [total, *keys]))
                if sum(stats[k] for k in keys) != stats[total]:
                    gaps.add("count_mismatch")
            if any(stats["resting_" + k] > stats[k] for k in categories):
                gaps.add("count_mismatch")
            if stats["conflict"] or stats["unresolved"] or stats["resting_local_cancel"]:
                gaps.add("unknown_or_conflicting_intent")
            if route == "unknown" and stats["attempts"]:
                gaps.add("unclassified_intent")
        maker = Counter(arms["post_only_exit"])
        full, partial, zero = (maker["resting_" + k] for k in ("full", "partial", "zero"))
        n = maker["resting_ack"]
        if not n:
            gaps.add("no_resting_" + phase)
        complete = n and full + partial + zero == n
        phases[phase] = _BaselinePhase(
            n=n,
            full=full,
            partial=partial,
            zero=zero,
            unconfirmed=maker["attempts"] - n,
            any_fill_rate=round((full + partial) / n, 8) if complete else None,
            wilson95=_wilson(full + partial, n) if complete else None,
        )
    validation = None
    if not gaps:
        train, test = phases["calibration"], phases["holdout"]
        validation = _baseline_score(
            train["full"] + train["partial"], train["n"], test["full"] + test["partial"], test["n"]
        )
    return _BaselineReport(
        schema="pair_basis_queue_journal_baseline_v1",
        status="INCOMPLETE_EVIDENCE" if gaps else "CONDITIONAL_BASELINE_ONLY",
        cohort="confirmed_resting_post_only_exits",
        target="any_fill_including_partial",
        interval_assumption="binomial_independent_orders",
        queue_fitted=False,
        live_authorized=False,
        gaps=sorted(gaps),
        phases=phases,
        validation=validation,
    )


_PROOFS = {
    "complete_submission_roster",
    "independent_order_join",
    "exchange_clock_alignment",
    "complete_books_and_prints",
    "causal_replay",
    "outcome_independent_horizon",
    "frozen_before_holdout",
}
_TOTALS = ("attempts", "resting_ack", "full", "partial", "zero", "resting_full", "resting_partial", "resting_zero")


def _observe(row, cutoff, counts, days, gaps):
    """Score only confirmed resting orders, including every confirmed zero."""
    fields = "ordinal route intent_ms admission qty filled_qty terminal_ms prediction"
    _check(isinstance(row, dict) and row.keys() == set(fields.split()) and row["route"] == "post_only_exit")
    counts["attempts"] += 1
    if row["admission"] not in ("resting", "rejected") or row["filled_qty"] is None or row["terminal_ms"] is None:
        gaps.add("unknown_outcome_or_admission")
        return
    qty, actual = _decimal(row["qty"]), _decimal(row["filled_qty"])
    _check(qty > 0 and actual <= qty)
    if not row["intent_ms"] <= _int(row["terminal_ms"]) < cutoff:
        gaps.add("censored_or_reversed_terminal")
        return
    outcome = "full" if actual == qty else "partial" if actual else "zero"
    counts[outcome] += 1
    pred = row["prediction"]
    if row["admission"] == "rejected":
        _check(actual == 0 and pred is None)
        return
    counts["resting_ack"] += 1
    counts["resting_" + outcome] += 1
    if pred is None:
        gaps.add("missing_prediction")
        return
    _check(pred.keys() == {"arrival_ms", "horizon_ms", "latest_input_ms", "filled_qty", "gap_free"})
    arrival, horizon = _int(pred["arrival_ms"]), _int(pred["horizon_ms"])
    if not (
        pred["gap_free"] is True
        and row["intent_ms"] < arrival < row["terminal_ms"]
        and arrival < horizon < cutoff
        and _int(pred["latest_input_ms"]) <= horizon
    ):
        gaps.add("unverified_queue_clock_or_coverage")
        return
    predicted = _decimal(pred["filled_qty"])
    _check(predicted <= qty)
    days.add(row["intent_ms"] // 86_400_000)
    counts["evaluated"] += 1
    counts["predicted_positive"] += int(predicted > 0)
    counts["false_positive"] += int(predicted > 0 == actual)
    counts["false_negative"] += int(actual > 0 == predicted)
    # Average per-order fractions so unlike instruments never share a lots denominator.
    delta = (predicted - actual) / qty
    counts["signed_error"] += delta
    counts["absolute_error"] += abs(delta)


def _score(stats):
    n = stats["evaluated"]
    return dict(
        observed_positive=stats["resting_full"] + stats["resting_partial"],
        predicted_positive=stats["predicted_positive"],
        false_positive=stats["false_positive"],
        false_negative=stats["false_negative"],
        fill_fraction_bias_bp=round(stats["signed_error"] * 10_000 / n),
        fill_fraction_mae_bp=round(stats["absolute_error"] * 10_000 / n),
    )


def evaluate_frozen(data) -> _FrozenReport:
    """Compare fixed, externally generated risk_averse_v1 predictions in two disjoint windows.

    Input has one anonymous row per PostOnly intent, ordered by local intent
    time. Independent journal totals are essential: a fill-only export cannot
    populate the negative class. This is diagnostics, not parameter search.
    """
    fields = "schema origin model start_ms split_ms end_ms frozen_ms min_resting min_days proofs journal rows"
    _check(isinstance(data, dict) and data.keys() == set(fields.split()))
    _check(data["schema"] == "pair_basis_queue_calibration_v1" and data["model"] == "risk_averse_v1")
    _check(data["origin"] in ("synthetic", "controlled_redacted"))
    start, split, end = (_int(data[k]) for k in ("start_ms", "split_ms", "end_ms"))
    _check(start < split < end and _int(data["frozen_ms"]) <= split)
    _check(isinstance(data["rows"], list) and data["proofs"].keys() == _PROOFS)
    min_n, min_days = _int(data["min_resting"]), _int(data["min_days"])
    journal = data["journal"]
    gaps = {"unverified_" + name for name in _PROOFS if data["proofs"][name] is not True}
    # An anonymous panel can swap labels within a phase without moving any
    # journal total. Only the host-side keyed join can score controlled data.
    if data["origin"] != "synthetic":
        gaps.add("missing_keyed_order_evidence")
    gaps.update(journal_baseline(journal)["gaps"])
    counts = {p: Counter() for p in _PHASES}
    days = {p: set() for p in _PHASES}
    previous = start
    with localcontext() as ctx:
        ctx.prec = 160
        for ordinal, row in enumerate(data["rows"], 1):
            ms = _int(row["intent_ms"])
            _check(previous <= ms < end and _int(row["ordinal"]) == ordinal)
            previous = ms
            phase = _PHASES[int(ms >= split)]
            _observe(row, split if ms < split else end, counts[phase], days[phase], gaps)
        for phase, stats in counts.items():
            expected = journal["phases"][phase]
            maker = expected["post_only_exit"]
            for k in _TOTALS:
                n = maker.get(k, 0)
                _check(type(n) is int and n >= 0)
                if n != stats[k]:
                    gaps.add("cohort_mismatch")
            if stats["attempts"] != sum(stats[k] for k in ("full", "partial", "zero")):
                gaps.add("unclassified_or_unresolved")
            if len(days[phase]) < min_days or stats["evaluated"] < min_n:
                gaps.add("insufficient_" + phase)
            if not stats["resting_zero"] or not (stats["resting_full"] + stats["resting_partial"]):
                gaps.add("missing_outcome_class")
        return _FrozenReport(
            schema="pair_basis_queue_calibration_report_v1",
            origin=data["origin"],
            model="risk_averse_v1",
            status="INCOMPLETE_EVIDENCE" if gaps else "FROZEN_DIAGNOSTICS_ONLY",
            fitted=False,
            live_authorized=False,
            provenance_verified=False,
            gaps=sorted(gaps),
            phases={
                p: _FrozenPhase(
                    attempts=c["attempts"],
                    resting_ack=c["resting_ack"],
                    evaluated=c["evaluated"],
                    days=len(days[p]),
                    score=None if gaps else _score(c),
                )
                for p, c in counts.items()
            },
        )


def main():
    try:
        report = evaluate_frozen(json.load(sys.stdin, object_pairs_hook=_unique))
    except (KeyError, TypeError, ValueError, AttributeError, ArithmeticError, RecursionError, OSError):
        print('{"status":"invalid_evidence"}')
        return 2
    print(json.dumps(report, sort_keys=True, allow_nan=False))
    return 0 if report["status"] == "FROZEN_DIAGNOSTICS_ONLY" else 1


if __name__ == "__main__":
    raise SystemExit(main())
