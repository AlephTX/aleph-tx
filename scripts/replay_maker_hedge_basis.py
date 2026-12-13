#!/usr/bin/env python3
"""Track 02 (`02_hedge_arbitrage`) research: executable maker-first basis replay (read-only).

Replaces "share of time the basis exceeds a hurdle" with an executable ledger:

* A causal fair basis ``bbar = EMA_tau(log maker_mid - log hedge_mid)`` (strictly prior data).
* The maker venue rests a bid/ask derived from the HEDGE venue touch so that, if filled,
  the entered basis beats fair by ``e(q) = e0 +/- k*q`` bps (inventory skew; reducing side
  needs less edge). Quotes join the maker best price (optionally improve one tick) and
  never cross. Quotes go live only after the maker-venue order delay.
* Fills require a public print STRICTLY through our price (no at-touch queue credit), with
  filled notional capped by the through-printed notional and the clip.
* Peak maker inventory (max_abs_clips) uses the quote's decision mid after each receipt.
  If same-millisecond fills lack reliable order, max_abs_clips_order_ambiguous flags a
  conservative peak computed before rounding. In-flight quotes can exceed Q_MAX.
* Every maker fill is hedged with a taker order on the hedge venue at the touch observed
  AFTER the hedge delay (speed bump + RTT); fees are charged on both legs.
* After the 10 h decision interval quoting stops and the residual pair is unwound with
  taker orders on both legs (terminal drain recorded separately).

Protocol: select on W19 (`selection_dev`), freeze, replay W24 (`holdout`) and W23
(`holdout_2`). Funding is NOT included (flagged); USDC/USDG pairs are flagged for the
cross-stablecoin policy. Aggregates only; research hypothesis, not live evidence.
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import lakehouse_grid as lg  # noqa: E402

STEP_MS = 100
WARMUP_MS = 15 * 60_000
DECISION_MS = lg.TEN_HOURS_MS
MAX_AGE_MS = 5_000
CLIP_USD = 1_000.0
Q_MAX = 4
SKEW_BPS_PER_CLIP = 0.5
MIN_FILLS = 20

E0_BPS = (1.0, 2.0, 3.0, 5.0, 8.0)
TAUS_S = (600.0, 3600.0)
IMPROVE = (False, True)
LEAD_BETAS = (0.0, 0.5, 1.0)

# (maker_venue, maker_market, hedge_venue, hedge_market, domain, label)
PAIRS: list[tuple[str, str, str, str, str, str]] = [
    ("arcus", "QQQ-USD", "lighter", "129", "rwa", "arcus>lighter QQQ"),
    ("arcus", "SPY-USD", "lighter", "128", "rwa", "arcus>lighter SPY"),
    ("arcus", "NVDA-USD", "lighter", "110", "rwa", "arcus>lighter NVDA"),
    ("arcus", "QQQ-USD", "lighter_robinhood", "25", "rwa", "arcus>lighter_rh QQQ"),
    ("arcus", "SPY-USD", "lighter_robinhood", "26", "rwa", "arcus>lighter_rh SPY"),
    ("arcus", "NVDA-USD", "lighter_robinhood", "15", "rwa", "arcus>lighter_rh NVDA"),
    ("arcus", "BTC-USD", "lighter", "1", "crypto", "arcus>lighter BTC"),
    ("arcus", "ETH-USD", "lighter", "0", "crypto", "arcus>lighter ETH"),
    ("lighter", "129", "arcus", "QQQ-USD", "rwa", "lighter>arcus QQQ"),
    ("lighter", "128", "arcus", "SPY-USD", "rwa", "lighter>arcus SPY"),
    ("lighter", "1", "arcus", "BTC-USD", "crypto", "lighter>arcus BTC"),
]

ORDER_DELAY_MS = {"arcus": 40, "lighter": 330, "lighter_robinhood": 230}
MAKER_FEE_BPS = {"arcus": 0.0, "lighter": 0.0, "lighter_robinhood": 0.0}
TAKER_FEE_BPS = {
    ("arcus", "rwa"): 1.15,  # level_4; level_0 = 2.25 reported as sensitivity
    ("arcus", "crypto"): 2.30,
    ("lighter", "rwa"): 0.0,
    ("lighter", "crypto"): 0.0,
    ("lighter_robinhood", "rwa"): 0.0,
    ("lighter_robinhood", "crypto"): 0.0,
}
SETTLEMENT = {"arcus": "USDG", "lighter": "USDC", "lighter_robinhood": "USDG"}


def _tick_from(prices) -> float:
    import numpy as np

    p = np.asarray(prices[np.isfinite(prices)][:20_000])
    if len(p) < 2:
        return 0.01
    d = np.diff(np.unique(np.round(p, 8)))
    d = d[d > 1e-9]
    return float(d.min()) if len(d) else 0.01


def simulate_maker_hedge(
    mk_bid, mk_ask, mk_age, hd_bid, hd_ask, hd_age,
    trades: dict[str, Any] | None,
    *,
    t0_ms: int,
    e0_bps: float,
    alpha: float,
    improve: bool,
    tick: float,
    lead_beta: float = 0.0,
    maker_delay_ms: int,
    hedge_delay_ms: int,
    maker_fee_bps: float,
    maker_taker_fee_bps: float,
    hedge_fee_bps: float,
    warmup_steps: int,
    decision_steps: int,
    max_age_steps: int,
    clip_usd: float = CLIP_USD,
    q_max: int = Q_MAX,
    skew_bps: float = SKEW_BPS_PER_CLIP,
    hedge_prints: dict[str, Any] | None = None,
    print_window_ms: int = 1_000,
) -> dict[str, Any]:
    """Pure causal ledger. ``trades`` = maker-venue prints {ts, sgn(+1 buy aggressor), px, sz}."""
    import numpy as np

    n = len(mk_bid)
    hp = hedge_prints if hedge_prints is not None and len(hedge_prints["ts"]) else None
    if n == 0:
        return {
            "fills": 0,
            "fills_bid": 0,
            "fills_ask": 0,
            "maker_notional_usd": 0.0,
            "total_notional_usd": 0.0,
            "pnl_usd": None,
            "verified_terminal_pnl_usd": None,
            "terminal_valuation_pnl_usd": None,
            "entry_cash_net_fees_usd": 0.0,
            "entry_fees_usd": 0.0,
            "modeled_drain_fees_usd": None,
            "mtm_before_drain_usd": None,
            "drain_cost_usd": None,
            "fees_usd": 0.0,
            "pnl_bps_of_maker_notional": None,
            "mean_entry_edge_vs_fair_bps": 0.0,
            "mean_hedge_slip_bps": 0.0,
            "max_abs_clips": 0.0,
            "max_abs_clips_order_ambiguous": False,
            "terminal_clips": None,
            "terminal_maker_qty": 0.0,
            "terminal_hedge_qty": 0.0,
            "terminal_maker_bbo_age_ms": None,
            "terminal_hedge_bbo_age_ms": None,
            "terminal_drain_status": "unverified_invalid_quote",
            "terminal_drain_verified": False,
            "hedge_print_checked": 0,
            "hedge_executions": 0,
            "hedge_print_coverage_status": "absent" if hp is None else "no_fills",
            "hedge_print_identity_conflicts": (
                int(np.sum(hp["identity_conflict"]))
                if (hp is not None and hp.get("identity_conflict") is not None)
                else 0
            ),
            "hedge_print_identity_unproven": (
                int(np.sum(hp["unproven_identity"]))
                if (hp is not None and hp.get("unproven_identity") is not None)
                else 0
            ),
            "hedge_stale_book_events": 0,
            "unhedged_fills": 0,
            "unhedged_notional_usd": 0.0,
            "hedge_complete": True,
            "pnl_print_hedge_usd": None,
            "pnl_print_hybrid_bbo_usd": None,
        }
    if trades is None or len(trades["ts"]) == 0:
        idx_end = n - 1
        return {
            "fills": 0,
            "fills_bid": 0,
            "fills_ask": 0,
            "maker_notional_usd": 0.0,
            "total_notional_usd": 0.0,
            "pnl_usd": 0.0,
            "verified_terminal_pnl_usd": 0.0,
            "terminal_valuation_pnl_usd": 0.0,
            "entry_cash_net_fees_usd": 0.0,
            "entry_fees_usd": 0.0,
            "modeled_drain_fees_usd": 0.0,
            "mtm_before_drain_usd": 0.0,
            "drain_cost_usd": 0.0,
            "fees_usd": 0.0,
            "pnl_bps_of_maker_notional": 0.0,
            "mean_entry_edge_vs_fair_bps": 0.0,
            "mean_hedge_slip_bps": 0.0,
            "max_abs_clips": 0.0,
            "max_abs_clips_order_ambiguous": False,
            "terminal_clips": 0.0,
            "terminal_maker_qty": 0.0,
            "terminal_hedge_qty": 0.0,
            "terminal_maker_bbo_age_ms": int(mk_age[idx_end]) * STEP_MS,
            "terminal_hedge_bbo_age_ms": int(hd_age[idx_end]) * STEP_MS,
            "terminal_drain_status": "flat",
            "terminal_drain_verified": True,
            "hedge_print_checked": 0,
            "hedge_executions": 0,
            "hedge_print_coverage_status": "absent" if hp is None else "no_fills",
            "hedge_print_identity_conflicts": (
                int(np.sum(hp["identity_conflict"]))
                if (hp is not None and hp.get("identity_conflict") is not None)
                else 0
            ),
            "hedge_print_identity_unproven": (
                int(np.sum(hp["unproven_identity"]))
                if (hp is not None and hp.get("unproven_identity") is not None)
                else 0
            ),
            "hedge_stale_book_events": 0,
            "unhedged_fills": 0,
            "unhedged_notional_usd": 0.0,
            "hedge_complete": True,
            "pnl_print_hedge_usd": None,
            "pnl_print_hybrid_bbo_usd": None,
        }
    res: dict[str, Any] = {"fills": 0}
    mk_mid = 0.5 * (mk_bid + mk_ask)
    hd_mid = 0.5 * (hd_bid + hd_ask)
    with np.errstate(invalid="ignore", divide="ignore"):
        b = np.log(mk_mid) - np.log(hd_mid)
    bbar = lg.ema_causal(b, alpha)
    # Quote computed at decision step k (time t0+(k+1)*step) is live in
    # [t0+(k+1)*step + delay, t0+(k+2)*step + delay)  ->  k = floor((ts-delay-t0)/step) - 1.
    maker = lg.normalize_sorted_prints(trades)
    assert maker is not None
    t_end_ms = t0_ms + n * STEP_MS
    inventory = lg.MakerInventory()
    pos_hd = 0.0
    cash = 0.0
    fees = 0.0
    mk_notional = 0.0
    hd_notional = 0.0
    edges: list[float] = []
    hedge_slip: list[float] = []
    fills_bid = fills_ask = 0
    max_q = 0.0
    peak_order_ambiguous = False
    print_delta = 0.0
    hedge_stale = 0
    unhedged_fills = 0
    unhedged_notional = 0.0
    hedge_executions = 0
    print_checked = 0
    hp = lg.normalize_sorted_prints(hp)
    hp_used = np.zeros(len(hp["ts"]), dtype=bool) if hp is not None else None
    last_k = warmup_steps + decision_steps
    for k, s, e in lg.maker_buckets(maker, t0_ms, t_end_ms, maker_delay_ms, STEP_MS):
        if k < warmup_steps or k >= last_k or k >= n:
            continue
        if mk_age[k] > max_age_steps or hd_age[k] > max_age_steps:
            continue
        mb, ma, hb, ha, fb = mk_bid[k], mk_ask[k], hd_bid[k], hd_ask[k], bbar[k]
        if not (mb > 0 and ma > mb and hb > 0 and ha > hb and fb == fb):
            continue
        # q_max gates quotes at decision time. In-flight quotes can still fill.
        decision_ms = t0_ms + (int(k) + 1) * STEP_MS
        q = inventory.before(decision_ms) * mk_mid[k] / clip_usd
        # Lead-adjusted hedge touch: if the maker venue already moved away from fair, the
        # (slower) hedge venue is expected to follow by lead_beta of the gap during the delay.
        if lead_beta:
            shift = math.exp(lead_beta * (b[k] - fb))
            hb, ha = hb * shift, ha * shift
        quotes = []
        if q < q_max:
            e_bid = e0_bps + skew_bps * q
            cap = hb * math.exp(fb - e_bid * 1e-4)
            bid_q = mb + tick if (improve and ma - mb > 1.5 * tick) else mb
            bid_q = min(bid_q, math.floor(cap / tick) * tick)
            if bid_q > 0 and bid_q < ma:
                quotes.append((1, bid_q))
        if q > -q_max:
            e_ask = e0_bps - skew_bps * q
            floor_ = ha * math.exp(fb + e_ask * 1e-4)
            ask_q = ma - tick if (improve and ma - mb > 1.5 * tick) else ma
            ask_q = max(ask_q, math.ceil(floor_ / tick) * tick)
            if ask_q > mb:
                quotes.append((-1, ask_q))
        starting_qty = inventory.total
        executed = []
        for side, qp in quotes:
            quote_filled = False
            for row, take_notional, ordered, keyed, first in lg.maker_quote_rows(maker, s, e, side, qp, clip_usd):
                tf = int(maker["ts"][row])
                qty = take_notional / qp
                executed.append((row, side * qty, keyed, None if first is None else side * first / qp))
                # maker leg
                cash -= side * qty * qp
                fees += qty * qp * maker_fee_bps * 1e-4
                inventory.fill(tf, side * qty)
                mk_notional += qty * qp
                quote_filled = True
                t_h = tf + hedge_delay_ms
                j_raw = (t_h - t0_ms) // STEP_MS - 1
                if t_h > t_end_ms or j_raw >= n:
                    unhedged_fills += 1
                    unhedged_notional += qty * qp
                    continue
                j = max(j_raw, 0)
                if hd_age[j] > max_age_steps:
                    # Hedge book stale at delayed hedge time: seek first FRESH book (bounded),
                    # and refuse to execute a fabricated hedge if search times out or hits EOF.
                    j_fresh = j
                    while j_fresh < n - 1 and hd_age[j_fresh] > max_age_steps and j_fresh - j < 600:
                        j_fresh += 1
                    hedge_stale += 1
                    j = j_fresh
                h_px = hd_bid[j] if side == 1 else hd_ask[j]
                if hd_age[j] > max_age_steps or not (h_px > 0):
                    unhedged_fills += 1
                    unhedged_notional += qty * qp
                    continue
                h_ref = hd_bid[k] if side == 1 else hd_ask[k]
                # hedge leg (opposite side, taker)
                cash += side * qty * h_px
                fees += qty * h_px * hedge_fee_bps * 1e-4
                pos_hd -= side * qty
                hedge_executions += 1
                if ordered and hp is not None and hp_used is not None:
                    t_exec_ms = max(t_h, t0_ms + (j + 1) * STEP_MS)
                    p_print = lg.match_exclusive_hedge_prints(
                        hp,
                        hp_used,
                        t_start_ms=t_exec_ms,
                        t_end_ms=min(t_exec_ms + print_window_ms, t_end_ms),
                        aggressor_sgn=-side,
                        qty=qty,
                    )
                    if p_print is not None:
                        print_delta += qty * (p_print - h_px) * (side - hedge_fee_bps * 1e-4)
                        print_checked += 1
                hd_notional += qty * h_px
                entered = math.log(qp) - math.log(h_px)
                edges.append(side * (fb - entered) * 1e4)
                hedge_slip.append(side * (h_px / h_ref - 1.0) * 1e4)
            if quote_filled:
                if side == 1:
                    fills_bid += 1
                else:
                    fills_ask += 1
        if executed:
            # Keep the original quote-decision mark, including the final bucket.
            peak, ambiguous = lg.maker_bucket_peak(maker, starting_qty, executed)
            max_q = max(max_q, peak * mk_mid[k] / clip_usd)
            peak_order_ambiguous |= ambiguous
    # Terminal drain at end of data with takers on both legs.
    pos_mk = inventory.total
    eps = 1e-12
    idx_end = n - 1
    has_mk = abs(pos_mk) > eps
    has_hd = abs(pos_hd) > eps
    mk_bid_end = float(mk_bid[idx_end])
    mk_ask_end = float(mk_ask[idx_end])
    mk_mid_end = float(mk_mid[idx_end])
    mk_age_end = int(mk_age[idx_end])
    hd_bid_end = float(hd_bid[idx_end])
    hd_ask_end = float(hd_ask[idx_end])
    hd_mid_end = float(hd_mid[idx_end])
    hd_age_end = int(hd_age[idx_end])
    mk_valid_px = (
        math.isfinite(mk_bid_end) and math.isfinite(mk_ask_end) and mk_bid_end > 0.0 and mk_ask_end > mk_bid_end
    )
    hd_valid_px = (
        math.isfinite(hd_bid_end) and math.isfinite(hd_ask_end) and hd_bid_end > 0.0 and hd_ask_end > hd_bid_end
    )
    mk_fresh = 0 <= mk_age_end <= max_age_steps
    hd_fresh = 0 <= hd_age_end <= max_age_steps
    entry_cash_net_fees = cash - fees
    cash_finite = math.isfinite(entry_cash_net_fees) and math.isfinite(fees)
    if not cash_finite:
        terminal_drain_status = "unverified_invalid_quote"
        terminal_drain_verified = False
    elif not has_mk and not has_hd:
        terminal_drain_status = "flat"
        terminal_drain_verified = True
    elif (not has_mk or (mk_valid_px and mk_fresh)) and (not has_hd or (hd_valid_px and hd_fresh)):
        terminal_drain_status = "verified"
        terminal_drain_verified = True
    elif (has_mk and not mk_valid_px) or (has_hd and not hd_valid_px):
        terminal_drain_status = "unverified_invalid_quote"
        terminal_drain_verified = False
    else:
        terminal_drain_status = "unverified_stale_quote"
        terminal_drain_verified = False

    can_value = cash_finite and (not has_mk or mk_valid_px) and (not has_hd or hd_valid_px)
    if can_value:
        mtm_pre: float | None = (
            entry_cash_net_fees
            + (pos_mk * mk_mid_end if has_mk else 0.0)
            + (pos_hd * hd_mid_end if has_hd else 0.0)
        )
        drain_cash = 0.0
        drain_fees: float | None = 0.0
        if has_mk:
            p = mk_bid_end if pos_mk > 0 else mk_ask_end
            drain_cash += pos_mk * p
            drain_fees += abs(pos_mk) * p * maker_taker_fee_bps * 1e-4
        if has_hd:
            p = hd_bid_end if pos_hd > 0 else hd_ask_end
            drain_cash += pos_hd * p
            drain_fees += abs(pos_hd) * p * hedge_fee_bps * 1e-4
        valuation_pnl: float | None = entry_cash_net_fees + drain_cash - drain_fees
        drain_cost: float | None = mtm_pre - valuation_pnl
    else:
        mtm_pre = None
        drain_fees = None
        valuation_pnl = None
        drain_cost = None

    if not has_mk:
        terminal_clips: float | None = 0.0
    elif mk_valid_px:
        terminal_clips = round(pos_mk * mk_mid_end / clip_usd, 2)
    else:
        terminal_clips = None

    print_coverage_status = lg.hedge_print_coverage(hp, hedge_executions, print_checked, unhedged_fills)

    if (
        terminal_drain_verified
        and valuation_pnl is not None
        and mtm_pre is not None
        and drain_cost is not None
        and drain_fees is not None
    ):
        pnl_usd_out: float | None = round(valuation_pnl, 4)
        total_fees_out = round(fees + drain_fees, 4)
        pnl_bps_out: float | None = round(valuation_pnl / mk_notional * 1e4, 3) if mk_notional else 0.0
        if hp is not None and hedge_executions > 0 and print_checked > 0:
            pnl_print_hybrid_out: float | None = round(valuation_pnl + print_delta, 4)
            pnl_print_out: float | None = (
                pnl_print_hybrid_out if print_coverage_status == "full" else None
            )
        else:
            pnl_print_hybrid_out = None
            pnl_print_out = None
        verified_pnl_out: float | None = round(valuation_pnl, 4)
    else:
        pnl_usd_out = None
        total_fees_out = round(fees, 4)
        pnl_bps_out = None
        pnl_print_hybrid_out = None
        pnl_print_out = None
        verified_pnl_out = None

    total_notional = mk_notional + hd_notional
    fills = fills_bid + fills_ask
    res.update(
        {
            "fills": fills,
            "fills_bid": fills_bid,
            "fills_ask": fills_ask,
            "maker_notional_usd": round(mk_notional, 2),
            "total_notional_usd": round(total_notional, 2),
            "pnl_usd": pnl_usd_out,
            "verified_terminal_pnl_usd": verified_pnl_out,
            "terminal_valuation_pnl_usd": round(valuation_pnl, 4) if valuation_pnl is not None else None,
            "entry_cash_net_fees_usd": round(entry_cash_net_fees, 4) if cash_finite else None,
            "entry_fees_usd": round(fees, 4) if math.isfinite(fees) else None,
            "modeled_drain_fees_usd": round(drain_fees, 4) if drain_fees is not None else None,
            "mtm_before_drain_usd": round(mtm_pre, 4) if mtm_pre is not None else None,
            "drain_cost_usd": round(drain_cost, 4) if drain_cost is not None else None,
            "fees_usd": total_fees_out if math.isfinite(fees) else None,
            "pnl_bps_of_maker_notional": pnl_bps_out,
            "mean_entry_edge_vs_fair_bps": round(float(np.mean(edges)), 3) if edges else 0.0,
            "mean_hedge_slip_bps": round(float(np.mean(hedge_slip)), 3) if hedge_slip else 0.0,
            "max_abs_clips": round(max_q, 2),
            "max_abs_clips_order_ambiguous": peak_order_ambiguous,
            "terminal_clips": terminal_clips,
            "terminal_maker_qty": round(pos_mk, 8),
            "terminal_hedge_qty": round(pos_hd, 8),
            "terminal_maker_bbo_age_ms": mk_age_end * STEP_MS,
            "terminal_hedge_bbo_age_ms": hd_age_end * STEP_MS,
            "terminal_drain_status": terminal_drain_status,
            "terminal_drain_verified": terminal_drain_verified,
            "hedge_print_checked": print_checked,
            "hedge_executions": hedge_executions,
            "hedge_print_coverage_status": print_coverage_status,
            "hedge_print_identity_conflicts": (
                int(np.sum(hp["identity_conflict"]))
                if (hp is not None and hp.get("identity_conflict") is not None)
                else 0
            ),
            "hedge_print_identity_unproven": (
                int(np.sum(hp["unproven_identity"]))
                if (hp is not None and hp.get("unproven_identity") is not None)
                else 0
            ),
            "hedge_stale_book_events": hedge_stale,
            "unhedged_fills": unhedged_fills,
            "unhedged_notional_usd": round(unhedged_notional, 2),
            "hedge_complete": unhedged_fills == 0,
            "pnl_print_hedge_usd": pnl_print_out,
            "pnl_print_hybrid_bbo_usd": pnl_print_hybrid_out,
        }
    )
    return res


def load_pair(con, lakehouse: Path, window: str, pair):
    mv, mm, hv, hm, domain, _ = pair
    camp = lg.WINDOWS[window][domain]
    mf = lg.campaign_files(lakehouse, "bbo_quotes", mv, camp)
    hf = lg.campaign_files(lakehouse, "bbo_quotes", hv, camp)
    ms, hs = lg.campaign_span(con, mf, mm), lg.campaign_span(con, hf, hm)
    if ms is None or hs is None:
        return None
    t0, t1 = max(ms[0], hs[0]), min(ms[1], hs[1])
    mc, mst = lg.load_bucket_rows(con, mf, mm, STEP_MS)
    hc, hst = lg.load_bucket_rows(con, hf, hm, STEP_MS)
    mg, hg = lg.build_grid(mc, mst, t0, t1, STEP_MS), lg.build_grid(hc, hst, t0, t1, STEP_MS)
    trades = lg.load_trades(con, lg.campaign_files(lakehouse, "public_trades", mv, camp), mm, t0, t1)
    hedge_prints = lg.load_trades(con, lg.campaign_files(lakehouse, "public_trades", hv, camp), hm, t0, t1)
    if mg is None or hg is None:
        return None
    return {
        "mk": mg,
        "hd": hg,
        "trades": trades,
        "hedge_prints": hedge_prints,
        "cadence": {"maker": mg.cadence, "hedge": hg.cadence},
        "t0": t0,
        "tick": _tick_from(mg.bid),
        "continuous_10h": (t1 - t0) >= WARMUP_MS + DECISION_MS
        and max(mst["max_gap_ms"], hst["max_gap_ms"]) <= 60_000,
        "maker_prints": 0 if trades is None else int(len(trades["ts"])),
        "span_h": round((t1 - t0) / 3_600_000, 3),
        "max_gap_ms": {"maker": mst["max_gap_ms"], "hedge": hst["max_gap_ms"]},
    }


def run_variant(data, pair, e0, tau_s, improve, lead_beta=0.0, arcus_taker_override: float | None = None):
    mv, _, hv, _, domain, _ = pair
    def taker(v):
        if v == "arcus" and arcus_taker_override is not None:
            return arcus_taker_override
        return TAKER_FEE_BPS[(v, domain)]
    return simulate_maker_hedge(
        data["mk"].bid, data["mk"].ask, data["mk"].age_steps,
        data["hd"].bid, data["hd"].ask, data["hd"].age_steps,
        data["trades"],
        t0_ms=data["t0"],
        e0_bps=e0,
        alpha=1.0 - math.exp(-STEP_MS / (tau_s * 1000.0)),
        improve=improve,
        tick=data["tick"],
        lead_beta=lead_beta,
        maker_delay_ms=ORDER_DELAY_MS[mv],
        hedge_delay_ms=ORDER_DELAY_MS[hv],
        maker_fee_bps=MAKER_FEE_BPS[mv],
        maker_taker_fee_bps=taker(mv),
        hedge_fee_bps=taker(hv),
        warmup_steps=WARMUP_MS // STEP_MS,
        decision_steps=DECISION_MS // STEP_MS,
        max_age_steps=MAX_AGE_MS // STEP_MS,
        hedge_prints=data.get("hedge_prints"),
    )


def select_params(grid: list[dict[str, Any]]) -> dict[str, Any] | None:
    ok = [
        r
        for r in grid
        if r["fills"] >= MIN_FILLS
        and r.get("pnl_usd") is not None
        and r["pnl_usd"] > 0
        and r.get("hedge_complete", True)
        and r.get("terminal_drain_verified", True)
    ]
    return max(ok, key=lambda r: float(r["pnl_usd"])) if ok else None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--lakehouse", type=Path, default=Path.home() / "aleph-tx-lakehouse")
    ap.add_argument("--output", type=Path, required=True)
    ap.add_argument("--pairs", default="")
    args = ap.parse_args()
    con = lg.connect()
    filt = [s.strip() for s in args.pairs.split(",") if s.strip()]
    pairs = [p for p in PAIRS if not filt or any(f in p[5] for f in filt)]
    out: dict[str, Any] = {
        "schema": "track02_maker_hedge_basis_v1",
        "protocol": "select on w19; frozen replay on w24 (holdout) and w23 (holdout_2)",
        "grid": {"e0_bps": E0_BPS, "tau_s": TAUS_S, "improve_one_tick": IMPROVE, "lead_beta": LEAD_BETAS},
        "variants_per_pair": len(E0_BPS) * len(TAUS_S) * len(IMPROVE) * len(LEAD_BETAS),
        "fixed": {"clip_usd": CLIP_USD, "q_max_clips": Q_MAX, "skew_bps_per_clip": SKEW_BPS_PER_CLIP,
                  "fill_rule": "strict trade-through only", "funding": "excluded"},
        "order_delay_ms": ORDER_DELAY_MS,
        "pairs": [],
    }
    for pair in pairs:
        rec: dict[str, Any] = {
            "label": pair[5],
            "maker": f"{pair[0]}:{pair[1]}",
            "hedge": f"{pair[2]}:{pair[3]}",
            "settlement": f"{SETTLEMENT[pair[0]]}/{SETTLEMENT[pair[2]]}",
            "cross_stablecoin": SETTLEMENT[pair[0]] != SETTLEMENT[pair[2]],
        }
        sel = load_pair(con, args.lakehouse, "w19", pair)
        if sel is None:
            rec["status"] = "missing_selection_data"
            out["pairs"].append(rec)
            continue
        rec["w19_continuous_10h"] = sel["continuous_10h"]
        rec["w19_maker_prints"] = sel["maker_prints"]
        rec["w19_span_h"] = sel["span_h"]
        rec["w19_max_gap_ms"] = sel["max_gap_ms"]
        grid = []
        for beta in LEAD_BETAS:
            for tau in TAUS_S:
                for imp in IMPROVE:
                    for e0 in E0_BPS:
                        r = run_variant(sel, pair, e0, tau, imp, beta)
                        r.update({"e0_bps": e0, "tau_s": tau, "improve": imp, "lead_beta": beta})
                        grid.append(r)
        rec["w19_positive_variants"] = sum(
            1
            for r in grid
            if r["fills"] >= MIN_FILLS
            and r.get("pnl_usd") is not None
            and r["pnl_usd"] > 0
            and r.get("hedge_complete", True)
            and r.get("terminal_drain_verified", True)
        )
        chosen = select_params(grid)
        rec["w19_best"] = chosen
        grid_keys = (
            "e0_bps",
            "tau_s",
            "improve",
            "lead_beta",
            "fills",
            "pnl_usd",
            "terminal_drain_status",
            "terminal_drain_verified",
            "terminal_valuation_pnl_usd",
            "maker_notional_usd",
            "unhedged_fills",
            "mean_hedge_slip_bps",
        )
        rec["w19_grid"] = [{k: r.get(k) for k in grid_keys} for r in grid]
        del sel
        if chosen is None:
            rec["status"] = "no_go_selection"
            out["pairs"].append(rec)
            print(json.dumps({"pair": pair[5], "status": "no_go"}), flush=True)
            continue
        frozen = {k: chosen[k] for k in ("e0_bps", "tau_s", "improve", "lead_beta")}
        rec["frozen_params"] = frozen
        oos_data_missing = False
        oos_complete = True
        oos_terminal_verified = True
        for w in ("w24", "w23"):
            data = load_pair(con, args.lakehouse, w, pair)
            if data is None:
                rec[w] = {"status": "missing"}
                oos_data_missing = True
                continue
            r = run_variant(data, pair, frozen["e0_bps"], frozen["tau_s"], frozen["improve"], frozen["lead_beta"])
            r["continuous_10h"] = data["continuous_10h"]
            r["span_h"] = data["span_h"]
            r["cadence"] = data["cadence"]
            r["max_gap_ms"] = data["max_gap_ms"]
            if not r.get("hedge_complete", True):
                oos_complete = False
            if not r.get("terminal_drain_verified", True):
                oos_terminal_verified = False
            if "arcus" in (pair[0], pair[2]) and pair[4] == "rwa":
                alt = run_variant(
                    data, pair, frozen["e0_bps"], frozen["tau_s"], frozen["improve"], frozen["lead_beta"],
                    arcus_taker_override=2.25
                )
                alt_hedge_ok = alt.get("hedge_complete", True)
                alt_terminal_ok = alt.get("terminal_drain_verified", True)
                r["arcus_level0_2p25_hedge_complete"] = alt_hedge_ok
                r["arcus_level0_2p25_terminal_drain_verified"] = alt_terminal_ok
                r["arcus_level0_2p25"] = alt.get("pnl_usd") if (alt_hedge_ok and alt_terminal_ok) else None
            rec[w] = r
        rec["oos_hedge_complete"] = oos_complete and not oos_data_missing
        rec["oos_terminal_drain_verified"] = oos_terminal_verified and not oos_data_missing
        if oos_data_missing:
            rec["status"] = "missing_oos_data"
        elif not oos_complete:
            rec["status"] = "evaluated_unhedged_oos"
        elif not oos_terminal_verified:
            rec["status"] = "evaluated_unverified_terminal_drain"
        else:
            rec["status"] = "evaluated"
        out["pairs"].append(rec)
        print(
            json.dumps(
                {
                    "pair": pair[5],
                    "frozen": frozen,
                    "w19": chosen.get("pnl_usd"),
                    "w24": rec.get("w24", {}).get("pnl_usd"),
                    "w23": rec.get("w23", {}).get("pnl_usd"),
                }
            ),
            flush=True,
        )
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(out, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
