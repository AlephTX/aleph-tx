"""In-place, retrospective queue diagnostics. Private keys never leave this process.

Each eligible intent needs exactly one independent venue observation. Rebuild
the predictions from frozen market windows, never from submitted fill labels.
No discovery, trading, parameter selection or authorization of live execution.
"""

from __future__ import annotations

import json
from collections import Counter, defaultdict
from contextlib import contextmanager
from decimal import Decimal, localcontext

if __package__:
    from . import pair_basis_queue_calibration as qc
    from .pair_basis_evidence import _unique, digest, label, natural, require
    from .pair_basis_journal import LEGS, ORDER, _pending, identity
    from .pair_basis_replay_market import Book, Order, Slot
else:
    import pair_basis_queue_calibration as qc
    from pair_basis_evidence import _unique, digest, label, natural, require
    from pair_basis_journal import LEGS, ORDER, _pending, identity
    from pair_basis_replay_market import Book, Order, Slot

MODELS = ("risk_averse_v1", "visible_ahead", "zero_ahead")
MS = 1_000_000
ZERO = Decimal(0)
_INVALID = (ValueError, TypeError, LookupError, ArithmeticError, AttributeError, OSError, RecursionError)


class _Gap(ValueError):
    pass


@contextmanager
def _stage(code):
    """Identify the failed invariant without copying private exception details."""
    try:
        yield
    except _INVALID:
        raise _Gap(code) from None


def _fields(row, fields):
    require(isinstance(row, dict) and row.keys() == set(fields.split()))


def _depth_shape(book):
    """Only explicit JSON pairs can establish depth. Never unpack keys or text."""
    for name in ("bids", "asks"):
        levels = book[name]
        require(isinstance(levels, list) and 0 < len(levels) <= 128)
        require(all(isinstance(level, list) and len(level) == 2 for level in levels))


def _index(rows):
    require(isinstance(rows, list))
    result = {label(row["client_id"]): row for row in rows}
    require(len(result) == len(rows))
    return result


def _prior_event(prior, row, cid, epoch, stamp, leg):
    """Only a coherent pre-window lifecycle can remove a potential self-order."""
    event = row["event"]
    if event == "intent_pending_create":
        require(cid not in prior and qc._route(row, epoch) == "post_only_exit" and qc._decimal(row["qty"]) > 0)
        prior[cid] = row, stamp, None, leg
        return
    pending, previous, ack, _ = prior[cid]
    require(previous <= stamp)
    oid = row.get("order_id")
    if ack is not None:
        require(oid == ack)
    if event == "intent_accepted202":
        require(row["status"] in ("resting", "uncertain"))
        prior[cid] = pending, stamp, label(oid), leg
        return
    if event == "intent_cancelled_locally":
        require(ack is None and oid is None)
    else:
        require(event == "intent_terminal")
        qc._outcome(row, qc._decimal(pending["qty"]))
    del prior[cid]


def _streams(journals, start, end, makers, slots, base, carried):
    """Tee the *same* records to the existing all-route audit and the maker join."""

    def capture(lines):
        header = None
        epoch = 0
        prior = {}
        owners = {}
        for raw in lines:
            r = raw if isinstance(raw, dict) else json.loads(raw, object_pairs_hook=_unique)
            event = r["event"]
            stamp = natural(r["journal_ns"])
            if event == "session_start":
                require(epoch < natural(r["session_epoch"]) <= 65535 and r["symbol"] in slots)
                header, epoch = r, r["session_epoch"]
                owners.clear()
            elif stamp < end * MS and event.startswith("intent_"):
                cid = label(r["client_id"])
                match = ORDER.fullmatch(cid)
                if event == "intent_pending_create" and ":post_only:" in r["kind"]:
                    require(match is not None and match[5] == "p")
                if match and match[5] == "p":
                    require(header and natural(header["journal_ns"]) <= stamp and int(match[3], 16) == epoch)
                    leg = "primary" if match[4] == "p" else "hedge"
                    if r.get("order_id") is not None:
                        # Venue identity is leg- and session-scoped, even across the window boundary.
                        require(owners.setdefault((leg, label(r["order_id"])), cid) == cid)
                    if stamp < start * MS:
                        _prior_event(prior, r, cid, epoch, stamp, leg)
                    elif cid not in prior:
                        if event == "intent_pending_create":
                            require(cid not in makers)
                            makers[cid] = {"header": header}
                        records = makers[cid]
                        require(event not in records and records["header"] is header)
                        records[event] = r
            yield r
        if header is None:
            raise ValueError("missing_session")
        cfg = slots[header["symbol"]]
        for pending, _, _, leg in prior.values():
            _, tif, _, market = pending["kind"].split(":", 3)
            require(tif == "post_only" and market == cfg[leg + "_market"].strip())
            require(pending["venue"] == cfg.get(leg + "_venue", base[leg]["venue"]))
            carried.add((label(pending["venue"]), label(market)))

    for lines in journals:
        yield capture(lines)


def _bind(config, cfg, records, obs, owners, cutoff):
    _fields(
        obs,
        "client_id order_id symbol primary_scope hedge_scope venue market market_id side qty price "
        "intent_ns terminal_ns admission arrival_ms terminal_ms observed_ms cancel_ms filled_qty window_digest",
    )
    header = records["header"]
    require(header["symbol"] == obs["symbol"] == cfg["pair_id"].strip())
    spec = {"pair_id": header["symbol"]}
    for leg in LEGS:
        spec[leg] = dict(
            venue=cfg.get(leg + "_venue", config["base"][leg]["venue"]),
            market=cfg[leg + "_market"].strip(),
            scope=obs[leg + "_scope"],
            market_id=obs["market_id"],
        )
    ns, venue = identity(config["portfolio_id"].strip(), spec)
    require(header["venue"] == venue)
    create = records["intent_pending_create"]
    actual = _pending(create, spec, ns, header["session_epoch"], False)
    require(actual.purpose == "p" and actual.reduce_only)
    target = spec[actual.leg]
    require(obs["market"] == target["market"] and obs["venue"] == target["venue"])
    require(obs["side"] == create["side"] and qc._decimal(obs["qty"]) == actual.requested)
    px = qc._decimal(create["price"])
    require(px == qc._decimal(obs["price"]))
    terminal = records["intent_terminal"]
    require(create["journal_ns"] == natural(obs["intent_ns"]) and terminal["journal_ns"] == natural(obs["terminal_ns"]))
    require(create["journal_ns"] % MS == terminal["journal_ns"] % MS == 0)
    actual.finish(terminal)
    require(actual.filled == qc._decimal(obs["filled_qty"]))
    require(actual.price is None or actual.price == px)
    oid = obs["order_id"]
    ack = records.get("intent_accepted202")
    if ack is not None:
        require(ack["status"] == obs["admission"] == "resting" and ack["order_id"] == label(oid))
    else:
        require(obs["admission"] == "rejected" and not actual.filled and obs["window_digest"] is None)
    require(terminal.get("order_id") == oid)
    domain = (obs["venue"], target["scope"], obs["market"])
    if oid is not None:
        key = (*domain, label(oid))
        require(key not in owners)
        owners.add(key)
    # Dispatch/journal timestamps are local supervision stamps. They don't
    # establish FIFO admission, effective cancellation or receipt time.
    intent_ms = create["journal_ns"] // MS
    require(
        intent_ms <= natural(obs["arrival_ms"]) <= natural(obs["terminal_ms"]) <= natural(obs["observed_ms"]) < cutoff
    )
    if ack is not None:
        require(intent_ms < obs["arrival_ms"] < obs["terminal_ms"] <= obs["terminal_ns"] // MS)
    if ack is not None and actual.filled < actual.requested:
        require(natural(obs["cancel_ms"]) == obs["terminal_ms"])
    else:
        require(obs["cancel_ms"] is None)
    return actual, target, domain


def _truth(obs, domain, fills, seen, cutoff, horizon, step):
    """Sum all independent fills against the terminal; label only the frozen time interval."""
    total, last = ZERO, 0
    eligible = defaultdict(Decimal)
    for row in fills:
        _fields(row, "client_id order_id venue scope market side fill_id qty price maker source_ms observed_ms")
        require((row["venue"], row["scope"], row["market"]) == domain)
        require(row["order_id"] == obs["order_id"] and row["side"] == obs["side"] and row["maker"] is True)
        key = (*domain, label(row["fill_id"]))
        require(key not in seen)
        seen.add(key)
        amount = qc._decimal(row["qty"])
        require(amount > 0 and amount % step == 0 and qc._decimal(row["price"]) == qc._decimal(obs["price"]))
        at = natural(row["source_ms"])
        require(obs["arrival_ms"] < at <= obs["terminal_ms"] and at <= natural(row["observed_ms"]) < cutoff)
        require(at != horizon)
        last = max(last, at)
        total += amount
        if at < horizon:
            eligible[at] += amount
    require(total == qc._decimal(obs["filled_qty"]))
    if total == qc._decimal(obs["qty"]):
        require(last == obs["terminal_ms"])
    else:
        require(last < obs["terminal_ms"])  # No fill/cancel tie.
    return eligible


def _replay(slot, intent, obs, window, horizon, cutoff, age, spent_prints):
    """Compare the three existing Order kernels on a common receipt-ordered local book."""
    _fields(window, "client_id order_id market venue arrival_ms horizon_ms complete_through_ms gap_free events")
    require(window["gap_free"] is True and digest(window) == obs["window_digest"])
    require(all(window[k] == obs[k] for k in ("client_id", "order_id", "market", "venue", "arrival_ms")))
    require(natural(window["horizon_ms"]) == horizon < natural(window["complete_through_ms"]) < cutoff)
    arrival = obs["arrival_ms"]
    # A complete fill MUST NOT shorten the model's exposure to future order flow.
    # A terminal with remainder is independently confirmed effective cancellation.
    stop = min(horizon, obs["cancel_ms"] or horizon)
    side, px = intent.side, qc._decimal(obs["price"])
    contract = slot.contracts[LEGS.index(intent.leg)]
    require(contract.market == obs["market"] and px % contract.tick == intent.requested % contract.step == 0)
    entry_source = 0
    book = None
    orders = {}
    volume = defaultdict(Decimal)
    trade_ids = set()
    previous = last_trade = 0
    events = window["events"]
    require(isinstance(events, list) and events)
    for seq, event in enumerate(events, 1):
        require(natural(event["seq"]) == seq)
        now = natural(event["available_ms"])
        require(previous <= now <= window["complete_through_ms"])
        # A whole segment ending without a quote can't establish healthy time.
        if now > arrival and previous < stop:
            require(book is not None and min(now, stop) - book.source <= age)
        previous = now
        if event["kind"] == "book":
            _fields(event, "seq available_ms kind book")
            _depth_shape(event["book"])
            book = Book.parse(event["book"], contract, now, book)
            if now >= stop:
                continue
            visible = book.queue(side, px, displayed=True)
            if now <= arrival:
                # The entry view is frozen strictly before the exchange stamp.
                require(now < arrival)
                entry_source = book.source
                orders.clear()
                if visible is None or side * (px - book.touch(side)) >= 0:
                    continue
                for model in MODELS:
                    orders[model] = Order(
                        slot,
                        True,
                        side,
                        intent.requested,
                        (px, px),
                        "post_only",
                        px,
                        obs["intent_ns"] // MS,
                        arrival,
                        queue=ZERO if model == "zero_ahead" else visible,
                    )
            else:
                require(visible is not None and book.source > arrival and side * (px - book.touch(side)) < 0)
                orders["risk_averse_v1"].observe_depth(book.source, visible)
            continue
        _fields(event, "seq available_ms kind source_ms aggressor px qty trade_id")
        require(event["kind"] == "trade" and event["aggressor"] in ("buy", "sell"))
        tid = label(event["trade_id"])
        require(tid not in trade_ids)
        trade_ids.add(tid)
        source = natural(event["source_ms"])
        require(last_trade <= source <= now)
        last_trade = source
        trade_px, quantity = qc._decimal(event["px"]), qc._decimal(event["qty"])
        require(trade_px > 0 and quantity > 0 and trade_px % contract.tick == quantity % contract.step == 0)
        if event["aggressor"] == obs["side"] or side * (trade_px - px) > 0 or not arrival <= source <= stop:
            continue
        require(arrival < source < stop and now < stop and now - source <= age and trade_px == px)
        key = (obs["venue"], obs["market"], tid)
        require(key not in spent_prints)
        spent_prints.add(key)
        volume[source] += quantity
        for name, order in orders.items():
            order.filled += order.print_qty(-side, px, quantity, source=source if name == "risk_averse_v1" else None)
    require(orders and book is not None and (previous >= stop or stop - book.source <= age))
    predicted = {name: o.filled for name, o in orders.items()}
    require(predicted["visible_ahead"] <= predicted["risk_averse_v1"] <= predicted["zero_ahead"])
    return volume, predicted, entry_source


def _measure(stats, actual, predicted, qty):
    stats["evaluated"] += 1
    stats["resting_full" if actual == qty else "resting_partial" if actual else "resting_zero"] += 1
    stats["predicted_positive"] += int(predicted > 0)
    stats["false_positive"] += int(predicted > 0 == actual)
    stats["false_negative"] += int(actual > 0 == predicted)
    group = "full" if predicted == qty else "partial" if predicted else "zero"
    stats[group + "_n"] += 1
    stats[group + "_hits"] += int(actual > 0)
    delta = (predicted - actual) / qty
    stats["signed_error"] += delta
    stats["absolute_error"] += abs(delta)


def _probability_check(train, test) -> dict:
    """Freeze a P(any fill) per prediction class. Never refit a missing class from validation."""
    calibration = {}
    error = bias = ZERO
    unseen = 0
    for group in ("zero", "partial", "full"):
        n, hits = train[group + "_n"], train[group + "_hits"]
        count, observed = test[group + "_n"], test[group + "_hits"]
        p = Decimal(hits) / n if n else None
        calibration[group] = dict(n=n, hits=hits, any_fill_rate=round(float(p), 8) if p is not None else None)
        if p is None:
            unseen += count
        else:
            error += observed * (1 - p) ** 2 + (count - observed) * p**2
            bias += count * p - observed
    return {
        "calibration": calibration,
        "unseen_rows": unseen,
        "holdout_brier": None if unseen else round(float(error / test["evaluated"]), 8),
        "holdout_bias_bp": None if unseen else round(bias * 10_000 / test["evaluated"]),
    }


def _evaluate(journals, config, data, start_ms, split_ms, end_ms, sources):
    if sources is None:
        with _stage("missing_external_source_receipt"):
            # A self-described controlled file and matching totals cannot
            # establish two independent observations of an execution.
            require(data["origin"] == "synthetic")
    slots = {label(c["pair_id"].strip()): c for c in config["pairs"]}
    require(len(slots) == len(config["pairs"]) == 38)
    makers, stamps, carried = {}, {}, set()
    with _stage("journal_integrity"):
        audit = qc.audit_journals(
            _streams(journals, start_ms, end_ms, makers, slots, config["base"], carried),
            start_ms=start_ms,
            split_ms=split_ms,
            end_ms=end_ms,
        )
        require(not qc.journal_baseline(audit)["gaps"])
        if sources is not None:
            require(data is None)
            stamps = {
                cid: (rows["intent_pending_create"]["journal_ns"], rows["intent_terminal"]["journal_ns"])
                for cid, rows in makers.items()
            }
    if sources is not None:
        data = sources.rebuild(stamps)
    _fields(
        data,
        "schema origin start_ms split_ms end_ms frozen_ms horizon_ms max_book_age_ms min_days min_resting "
        "proofs orders fills windows slots",
    )
    require(data["schema"] == "pair_basis_queue_join_v1" and data["origin"] in ("synthetic", "controlled"))
    require([natural(data[k]) for k in ("start_ms", "split_ms", "end_ms")] == [start_ms, split_ms, end_ms])
    require(natural(data["frozen_ms"]) <= start_ms < split_ms < end_ms)
    age, duration = natural(data["max_book_age_ms"]), natural(data["horizon_ms"])
    days, minimum = natural(data["min_days"]), natural(data["min_resting"])
    proofs = data["proofs"]
    require(proofs.keys() == qc._PROOFS and all(v is True for v in proofs.values()))
    with _stage("cohort_mismatch"):
        orders, windows = _index(data["orders"]), _index(data["windows"])
        require(orders.keys() == makers.keys())
        resting = {key for key, rows in makers.items() if "intent_accepted202" in rows}
        require(windows.keys() == resting)
        require(data["slots"].keys() == {orders[key]["symbol"] for key in resting})
        fills = defaultdict(list)
        require(isinstance(data["fills"], list))
        for row in data["fills"]:
            require(row["client_id"] in resting)
            fills[row["client_id"]].append(row)
    owners, seen = set(), set()
    used = defaultdict(list)
    spent_prints = set()
    stats = {p: {m: Counter() for m in MODELS} for p in qc._PHASES}
    observed_days = {p: set() for p in qc._PHASES}
    for cid, records in makers.items():
        with _stage("order_terminal_mismatch"):
            obs = orders[cid]
            cfg = slots[obs["symbol"]]
            intent_ms = records["intent_pending_create"]["journal_ns"] // MS
            phase = qc._PHASES[int(intent_ms >= split_ms)]
            cutoff = split_ms if intent_ms < split_ms else end_ms
            intent, target, domain = _bind(config, cfg, records, obs, owners, cutoff)
        if cid not in resting:
            continue
        with _stage("unverified_prior_maker"):
            # A later local terminal cannot supply the missing independent
            # lifecycle of an order already outstanding at registration.
            require((obs["venue"], target["market"]) not in carried)
        horizon = obs["arrival_ms"] + duration
        slot = Slot.parse(obs["symbol"], data["slots"][obs["symbol"]], start_ms)
        require(all(c.market == cfg[k + "_market"].strip() for k, c in zip(LEGS, slot.contracts, strict=True)))
        with _stage("independent_fill_mismatch"):
            actually_filled = _truth(
                obs, domain, fills[cid], seen, cutoff, horizon, slot.contracts[LEGS.index(intent.leg)].step
            )
        with _stage("market_window_gap"):
            volume, predictions, entry_source = _replay(
                slot, intent, obs, windows[cid], horizon, cutoff, age, spent_prints
            )
            require(entry_source >= start_ms)
        with _stage("unconfirmed_print_volume"):
            require(all(volume[stamp] >= amount for stamp, amount in actually_filled.items()))
        used[obs["venue"], target["market"]].append((obs["arrival_ms"], horizon, obs["terminal_ms"], entry_source))
        measured = sum(actually_filled.values(), ZERO)
        observed_days[phase].add(intent_ms // 86_400_000)
        for model in MODELS:
            _measure(stats[phase][model], measured, predictions[model], intent.requested)
    with _stage("overlapping_market_orders"):
        for intervals in used.values():
            intervals.sort()
            # A real order can outlive the frozen prediction horizon. Even after
            # it ends a delayed image can still include our old displayed size.
            # Require both disjoint simulations and a strictly newer entry image.
            for (_, horizon, terminal, _), (arrival, _, _, source) in zip(intervals, intervals[1:], strict=False):
                require(horizon <= arrival and terminal < source)
    gaps, phases = set(), {}
    for phase, models in stats.items():
        base = models["risk_averse_v1"]
        arm = audit["phases"][phase]["post_only_exit"]
        n = base["evaluated"]
        require(n == arm["resting_ack"])
        if n < minimum or len(observed_days[phase]) < days:
            gaps.add("insufficient_" + phase)
        if not 0 < base["resting_zero"] < n:
            gaps.add("missing_outcome_class")
        phases[phase] = dict(
            attempts=arm["attempts"],
            evaluated=n,
            days=len(observed_days[phase]),
            full=base["resting_full"],
            partial=base["resting_partial"],
            zero=base["resting_zero"],
            scores=None,
        )
    if not gaps:
        for phase, models in stats.items():
            phases[phase]["scores"] = {name: qc._score(counts) for name, counts in models.items()}
    return dict(
        schema="pair_basis_queue_join_report_v1",
        origin=data["origin"],
        fitted=False,
        live_authorized=False,
        provenance_verified=False,
        target="fixed_horizon_with_observed_cancels",
        status="INCOMPLETE_EVIDENCE" if gaps else "FROZEN_DIAGNOSTICS_ONLY",
        gaps=sorted(gaps),
        phases=phases,
        probability_check=None
        if gaps
        else {m: _probability_check(stats["calibration"][m], stats["holdout"][m]) for m in MODELS},
    )


def evaluate_joined(journals, config, data, *, start_ms, split_ms, end_ms, sources=None) -> dict:
    """Never return a label, key, path, time or user-supplied error from this boundary."""
    try:
        with localcontext() as ctx:
            ctx.prec = 160
            result = _evaluate(journals, config, data, start_ms, split_ms, end_ms, sources)
            if sources is not None:
                result["separate_streams_checked"] = True
            return result
    except _INVALID as err:
        return dict(
            schema="pair_basis_queue_join_report_v1",
            status="INCOMPLETE_EVIDENCE",
            gaps=[err.args[0] if isinstance(err, _Gap) else "invalid_join_contract"],
            fitted=False,
            live_authorized=False,
            provenance_verified=False,
            phases={},
        )
