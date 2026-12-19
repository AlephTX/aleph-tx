//! Pure observation, realized-edge, fee-estimation, and passive-exit eligibility math for
//! [`super::super::PairBasisCoordinator`].

use super::LegQuoteOrder;
use crate::runtime::venue_port::LegRole;
use crate::strategy::basis_core::{BasisCoreConfig, NormalizedLegBook};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{PairBasisConfig, PairBasisMetrics};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Increment `valid_observations` and best observed edges ONLY when BOTH raw books passed
/// monotonic order/freshness admission, FX is valid, and FX-scaled `book_problem` is `None`.
pub(in super::super) fn record_trusted_book_observation(
    core_cfg: &BasisCoreConfig,
    now_ms: u64,
    eval_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    books_admissible: bool,
    fx_valid: bool,
    metrics: &mut PairBasisMetrics,
) {
    if books_admissible
        && fx_valid
        && core_cfg
            .book_problem(now_ms, eval_primary, hedge_book)
            .is_none()
        && let (Some(p_bid), Some(p_ask), Some(h_bid), Some(h_ask)) = (
            eval_primary.bid_px.to_f64(),
            eval_primary.ask_px.to_f64(),
            hedge_book.bid_px.to_f64(),
            hedge_book.ask_px.to_f64(),
        )
        && p_bid.is_finite()
        && p_ask.is_finite()
        && h_bid.is_finite()
        && h_ask.is_finite()
        && p_ask > 0.0
        && h_ask > 0.0
    {
        let first_valid_obs = metrics.valid_observations == 0;
        metrics.valid_observations += 1;
        let long_p_short_h = ((h_bid - p_ask) / p_ask) * 10_000.0;
        let short_p_long_h = ((p_bid - h_ask) / h_ask) * 10_000.0;
        if first_valid_obs || long_p_short_h > metrics.best_long_primary_edge_bp {
            metrics.best_long_primary_edge_bp = long_p_short_h;
        }
        if first_valid_obs || short_p_long_h > metrics.best_short_primary_edge_bp {
            metrics.best_short_primary_edge_bp = short_p_long_h;
        }
    }
}

/// Compute FX-adjusted realized gross edge (bps) strictly from exchange-reported average fill
/// prices on both legs; returns `None` whenever either leg lacks an authoritative fill price.
pub(in super::super) fn compute_realized_pair_edge_bps(
    first_leg: LegRole,
    first_buy: bool,
    first_avg_px: Option<Decimal>,
    second_avg_px: Option<Decimal>,
    primary_price_scale: Decimal,
) -> Option<f64> {
    let p1 = first_avg_px?.to_f64()?;
    let p2 = second_avg_px?.to_f64()?;
    let scale = primary_price_scale.to_f64()?;
    if !(p1.is_finite()
        && p2.is_finite()
        && scale.is_finite()
        && p1 > 0.0
        && p2 > 0.0
        && scale > 0.0)
    {
        return None;
    }
    let (e1, e2) = match first_leg {
        LegRole::Primary => (p1 * scale, p2),
        LegRole::Hedge => (p1, p2 * scale),
    };
    let edge = if first_buy {
        ((e2 - e1) / e1) * 10_000.0
    } else {
        ((e1 - e2) / e2) * 10_000.0
    };
    edge.is_finite().then_some(edge)
}

/// Estimate 2-leg execution fees (`est_cycle_fee_bps`, `est_fee_usd`) distinguishing passive
/// `PostOnly` Leg-1 fills (`maker_fee_bps`) from IOC taker fills (`taker_fee_bps`), plus any
/// taker orphan-unwind on `first_leg` (`qtys.2`, which is `0` when an exit recovery closes
/// `second_leg` and is already included in `qtys.1`).
pub(in super::super) fn estimate_cycle_fees(
    cfg: &PairBasisConfig,
    first_leg: LegRole,
    first_leg_passive: bool,
    qtys: (Decimal, Decimal, Decimal),
    pxs: (Option<Decimal>, Option<Decimal>, f64),
) -> (f64, f64) {
    let (first_spec, second_spec) = match first_leg {
        LegRole::Primary => (&cfg.primary, &cfg.hedge),
        LegRole::Hedge => (&cfg.hedge, &cfg.primary),
    };
    let l1_bps = if first_leg_passive {
        first_spec.maker_fee_bps
    } else {
        first_spec.taker_fee_bps
    };
    let l2_bps = second_spec.taker_fee_bps;
    let cycle_bps = l1_bps + l2_bps;
    let fallback = if pxs.2.is_finite() && pxs.2 > 0.0 {
        pxs.2
    } else {
        0.0
    };
    let p1 = pxs
        .0
        .and_then(|d| d.to_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(fallback);
    let p2 = pxs
        .1
        .and_then(|d| d.to_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(fallback);
    let q1 = qtys.0.abs().to_f64().unwrap_or(0.0);
    let q2 = qtys.1.abs().to_f64().unwrap_or(0.0);
    let qu = qtys.2.abs().to_f64().unwrap_or(0.0);
    let fee_usd =
        (q1 * p1 * l1_bps + q2 * p2 * l2_bps + qu * p1 * first_spec.taker_fee_bps) / 10_000.0;
    (
        if cycle_bps.is_finite() {
            cycle_bps
        } else {
            0.0
        },
        if fee_usd.is_finite() { fee_usd } else { 0.0 },
    )
}

/// Combine two fill slices on the same leg into an authoritative VWAP, returning `None` if any
/// positive-quantity slice lacks a fill price (never fabricating partial averages).
pub(in super::super) fn combine_fill_vwap(
    q1: Decimal,
    px1: Option<Decimal>,
    q2: Decimal,
    px2: Option<Decimal>,
) -> Option<Decimal> {
    if q2 <= Decimal::ZERO {
        return px1;
    }
    if q1 <= Decimal::ZERO {
        return px2;
    }
    let (Some(p1), Some(p2)) = (px1, px2) else {
        return None;
    };
    let total = q1 + q2;
    if total <= Decimal::ZERO {
        return None;
    }
    Some((q1 * p1 + q2 * p2) / total)
}

/// Inputs for [`should_use_passive_leg1_exit`].
#[derive(Debug, Clone, Copy)]
pub(in super::super) struct PassiveExitEval<'a> {
    pub(in super::super) first_leg: LegRole,
    pub(in super::super) first_buy: bool,
    pub(in super::super) reduce_only: bool,
    pub(in super::super) timed_out: bool,
    pub(in super::super) qty: Decimal,
    pub(in super::super) primary_book: &'a NormalizedLegBook,
    pub(in super::super) hedge_book: &'a NormalizedLegBook,
    pub(in super::super) primary_limit_px: Decimal,
    pub(in super::super) hedge_limit_px: Decimal,
    pub(in super::super) primary_price_scale: Decimal,
}

/// Compute the FX-normalized L2-VWAP crossing exit edge (bps, gross before fees) across BOTH legs
/// for `eval.qty` within `(primary_limit_px, hedge_limit_px)` in each leg's native currency.
/// Returns `None` when either leg lacks full displayed L2 depth within its limit price.
#[must_use]
pub(in super::super) fn l2_crossing_exit_edge_bps(eval: PassiveExitEval<'_>) -> Option<f64> {
    let primary_buy = match eval.first_leg {
        LegRole::Primary => eval.first_buy,
        LegRole::Hedge => !eval.first_buy,
    };
    let primary_vwap =
        eval.primary_book
            .vwap_within_limit(primary_buy, eval.primary_limit_px, eval.qty)?;
    let hedge_vwap =
        eval.hedge_book
            .vwap_within_limit(!primary_buy, eval.hedge_limit_px, eval.qty)?;
    let scale = if eval.primary_price_scale > Decimal::ZERO {
        eval.primary_price_scale
    } else {
        Decimal::ONE
    };
    let (p_vwap, h_vwap, scale_f) = (
        primary_vwap.to_f64()?,
        hedge_vwap.to_f64()?,
        scale.to_f64()?,
    );
    let p_eval = p_vwap * scale_f;
    let (v1, v2) = match eval.first_leg {
        LegRole::Primary => (p_eval, h_vwap),
        LegRole::Hedge => (h_vwap, p_eval),
    };
    if !v1.is_finite() || !v2.is_finite() || v1 <= 0.0 || v2 <= 0.0 {
        return None;
    }
    let edge_bp = if eval.first_buy {
        (v2 - v1) / v1 * 10_000.0
    } else {
        (v1 - v2) / v1 * 10_000.0
    };
    edge_bp.is_finite().then_some(edge_bp)
}

/// Shared eligibility predicate for passive `PostOnly` Leg-1 exits.
///
/// Used by both [`should_use_passive_leg1_exit`] and the paired-execution telemetry counter so
/// US RTH IOC routing (`passive_exit_disable_during_us_rth`) never inflates
/// `passive_exit_ioc_bypasses`.
#[must_use]
pub(in super::super) fn is_passive_leg1_exit_eligible(
    cfg: &PairBasisConfig,
    reduce_only: bool,
    timed_out: bool,
    regime: SessionRegime,
) -> bool {
    reduce_only
        && !timed_out
        && cfg.passive_exit_wait_ms > 0
        && !(cfg.passive_exit_disable_during_us_rth && regime == SessionRegime::UsRth)
}

/// Decide whether a paired order should rest a passive `PostOnly` Leg-1 exit quote instead of
/// crossing immediately via IOC.
///
/// Always returns `false` when [`is_passive_leg1_exit_eligible`] is `false` (entries, timed-out
/// exits, `passive_exit_wait_ms == 0`, or US RTH when `passive_exit_disable_during_us_rth` is
/// enabled). When `passive_exit_ioc_bypass_edge_bp` is configured, uses
/// [`l2_crossing_exit_edge_bps`] so passive `PostOnly` is bypassed into immediate dual-IOC only
/// when BOTH legs carry full L2 depth AND the true VWAP crossing exit edge is `>= threshold`
/// (preventing thin L1 top-of-book mirages from triggering costly L2 sweep slippage).
#[must_use]
pub(in super::super) fn should_use_passive_leg1_exit(
    cfg: &PairBasisConfig,
    eval: PassiveExitEval<'_>,
    regime: SessionRegime,
) -> bool {
    if !is_passive_leg1_exit_eligible(cfg, eval.reduce_only, eval.timed_out, regime) {
        return false;
    }
    let Some(bypass_bp) = cfg
        .passive_exit_ioc_bypass_edge_bp
        .filter(|v| v.is_finite())
    else {
        return true;
    };
    !l2_crossing_exit_edge_bps(eval).is_some_and(|edge| edge >= bypass_bp)
}

/// Inclusive `[min_ts_ms, max_ts_ms]` freshness/skew window for a single hedge `(source_ms, receipt_ms)`.
pub(super) fn quote_valid_window(
    cfg: &BasisCoreConfig,
    source_ms: u64,
    receipt_ms: u64,
) -> Option<(u64, u64)> {
    if receipt_ms == 0 || source_ms == 0 {
        return None;
    }
    let max_age = cfg.max_hedge_book_age_ms;
    let skew = cfg.max_venue_clock_skew_ms;
    let valid_from = receipt_ms.max(source_ms.saturating_sub(skew));
    let valid_until = receipt_ms
        .saturating_add(max_age)
        .min(source_ms.saturating_add(max_age).saturating_add(skew));
    (valid_from <= valid_until).then_some((valid_from, valid_until))
}

pub(super) fn intersect_window(a: Option<(u64, u64)>, b: Option<(u64, u64)>) -> Option<(u64, u64)> {
    let ((a_lo, a_hi), (b_lo, b_hi)) = (a?, b?);
    let (lo, hi) = (a_lo.max(b_lo), a_hi.min(b_hi));
    (lo <= hi).then_some((lo, hi))
}

/// Conservative `Decimal` upper bound of `last_mid_px` whenever retained hedge valuation exceeds
/// the current hedge book mid (e.g., after exact same-source healing preserves a higher price
/// floor). Returns `None` on normal ticks (`last_mid_px <= book_mid`) to avoid float perturbation.
pub(in super::super) fn hedge_valuation_floor_px(
    hedge_book: &NormalizedLegBook,
    last_mid_px: f64,
) -> Option<Decimal> {
    if !last_mid_px.is_finite() || last_mid_px <= 0.0 {
        return None;
    }
    let book_mid = hedge_book
        .bid_px
        .to_f64()
        .zip(hedge_book.ask_px.to_f64())
        .map(|(b, a)| 0.5 * (b + a))
        .filter(|m| m.is_finite() && *m > 0.0)?;
    if last_mid_px <= book_mid {
        return None;
    }
    Some(
        Decimal::try_from(last_mid_px)
            .ok()
            .max(Decimal::from_f64_retain(last_mid_px))
            .filter(|d| *d > Decimal::ZERO)
            .unwrap_or(Decimal::MAX),
    )
}

pub(super) struct LegAdmissionReasons {
    pub(super) time_regressed: &'static str,
    pub(super) same_ms_conflict: &'static str,
    pub(super) stale_book: &'static str,
}

pub(super) const PRIMARY_ADMISSION_REASONS: LegAdmissionReasons = LegAdmissionReasons {
    time_regressed: "primary_book_time_regressed",
    same_ms_conflict: "primary_book_same_ms_conflict",
    stale_book: "stale_primary_book",
};

pub(super) const HEDGE_ADMISSION_REASONS: LegAdmissionReasons = LegAdmissionReasons {
    time_regressed: "hedge_book_time_regressed",
    same_ms_conflict: "hedge_book_same_ms_conflict",
    stale_book: "stale_hedge_book",
};

pub(super) fn check_leg_entry_admission(
    order: LegQuoteOrder,
    now_ms: u64,
    max_book_age_ms: u64,
    reasons: &LegAdmissionReasons,
) -> Result<u64, &'static str> {
    let eff_receipt_ms = match order {
        LegQuoteOrder::Fresh {
            effective_receipt_ms,
        }
        | LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms,
        } => effective_receipt_ms,
        LegQuoteOrder::TimeRegressed => return Err(reasons.time_regressed),
        LegQuoteOrder::SameSourceConflict => return Err(reasons.same_ms_conflict),
        LegQuoteOrder::InvalidBook => return Err(reasons.stale_book),
    };
    if eff_receipt_ms == 0
        || eff_receipt_ms > now_ms
        || now_ms.saturating_sub(eff_receipt_ms) > max_book_age_ms
    {
        return Err(reasons.stale_book);
    }
    Ok(eff_receipt_ms)
}

pub(super) fn effective_receipt_ms(order: LegQuoteOrder) -> Option<u64> {
    match order {
        LegQuoteOrder::Fresh {
            effective_receipt_ms,
        }
        | LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms,
        } => Some(effective_receipt_ms),
        LegQuoteOrder::SameSourceConflict
        | LegQuoteOrder::TimeRegressed
        | LegQuoteOrder::InvalidBook => None,
    }
}

/// Returns `true` when `book.source_ms` already exceeded `max_venue_clock_skew_ms` ahead of its
/// own local `receipt_ms` when received, preventing a future-skewed cached quote from silently
/// becoming valid later just because wall clock caught up.
pub(in super::super) fn is_book_future_skewed_at_receipt(
    core_cfg: &BasisCoreConfig,
    book: &NormalizedLegBook,
) -> bool {
    book.receipt_ms > 0
        && book.source_ms
            > book
                .receipt_ms
                .saturating_add(core_cfg.max_venue_clock_skew_ms)
}

/// Strict admission-before-pricing gate for `reduce_only` Leg-2 fresh/supervised repricing.
///
/// Verifies per-leg source/receipt freshness and clock-skew bounds at the actual `dispatch_ms`
/// clock, enforces monotonic order and original `effective_receipt_ms` freshness, and rejects
/// candidates affected by same-source conflicts, superseded sources, or pin-capacity overflow.
pub(in super::super) fn is_exit_leg2_candidate_admissible(
    core_cfg: &BasisCoreConfig,
    book_order: &super::BookOrderState,
    leg: LegRole,
    book: &NormalizedLegBook,
    order: LegQuoteOrder,
    dispatch_ms: u64,
) -> bool {
    let (state, max_age_ms, reasons, problem) = match leg {
        LegRole::Primary => (
            &book_order.primary_quote,
            core_cfg.max_primary_book_age_ms,
            &PRIMARY_ADMISSION_REASONS,
            core_cfg.primary_book_problem(dispatch_ms, book),
        ),
        LegRole::Hedge => (
            &book_order.hedge_quote,
            core_cfg.max_hedge_book_age_ms,
            &HEDGE_ADMISSION_REASONS,
            core_cfg.hedge_book_problem(dispatch_ms, book),
        ),
    };
    !is_book_future_skewed_at_receipt(core_cfg, book)
        && problem.is_none()
        && !state.has_pin_overflow()
        && !state.is_in_pin_overflow_range(book.source_ms)
        && book.source_ms == state.source_ms
        && !state.same_source_conflicted
        && check_leg_entry_admission(order, dispatch_ms, max_age_ms, reasons).is_ok()
}

#[cfg(test)]
mod passive_rth_gate_tests {
    use super::*;
    use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};

    fn test_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
        VenueMarketSpec {
            venue,
            market: market.to_owned(),
            asset_class: "equity".to_owned(),
            tier: "growth".to_owned(),
            settlement_currency: Some("USDC".to_owned()),
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: Decimal::new(1, 2),
            min_order_size: Decimal::new(1, 2),
            min_order_notional_usd: 10.0,
            shm_exchange_id: None,
            shm_symbol_id: None,
        }
    }

    fn test_cfg(disable_rth: bool, bypass_bp: Option<f64>) -> PairBasisConfig {
        PairBasisConfig {
            pair_id: "rth_gate_test".to_owned(),
            primary: test_spec(VenueKind::Arcus, "NVDA-USD"),
            hedge: test_spec(VenueKind::TradeXyz, "xyz:NVDA"),
            entry_bp: 6.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: true,
            clip_usd: 20.0,
            max_notional_usd: 40.0,
            max_order_usd: 50.0,
            max_total_notional_usd: 40.0,
            max_hold_ms: 3_600_000,
            max_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 8.0,
            orphan_unwind_slippage_bps: 25.0,
            daily_loss_limit_pct: 0.05,
            first_leg_override: None,
            dual_taker_required: true,
            cross_stablecoin_max_depeg_bps: 30.0,
            cross_stablecoin_max_fx_age_ms: 60_000,
            dry_run: false,
            shm_bbo_path: None,
            shm_depth_path: None,
            leg1_edge_bounded_min_net_bps: None,
            passive_exit_wait_ms: 3_500,
            passive_exit_improve_inside_spread: true,
            passive_exit_cancel_edge_floor_bps: 1.5,
            passive_exit_ioc_bypass_edge_bp: bypass_bp,
            passive_exit_disable_during_us_rth: disable_rth,
            orphan_unwind_cooldown_ms: 0,
            exit_taper_start_ms: None,
            exit_taper_floor_bp: None,
            timeout_exit_min_edge_bp: None,
            spread_cost_entry_coeff: 0.0,
            toxicity_guard: Default::default(),
        }
    }

    fn l1_book(bid: &str, ask: &str) -> NormalizedLegBook {
        NormalizedLegBook::from_l1(
            1_700_000_000_000,
            1_700_000_000_000,
            bid.parse().unwrap(),
            Decimal::from(10),
            ask.parse().unwrap(),
            Decimal::from(10),
        )
        .unwrap()
    }

    #[test]
    fn passive_exit_us_rth_gate_disables_only_us_rth_and_syncs_eligibility() {
        let p_marginal = l1_book("100.005", "100.015");
        let h_book = l1_book("99.99", "100.00");
        let eval = PassiveExitEval {
            first_leg: LegRole::Hedge,
            first_buy: true,
            reduce_only: true,
            timed_out: false,
            qty: Decimal::new(2, 1),
            primary_book: &p_marginal,
            hedge_book: &h_book,
            primary_limit_px: Decimal::new(9995, 2),
            hedge_limit_px: Decimal::new(10004, 2),
            primary_price_scale: Decimal::ONE,
        };

        // Default (`false`): passive exit stays eligible and active across all 4 regimes.
        let cfg_default = test_cfg(false, Some(2.5));
        for regime in [
            SessionRegime::UsRth,
            SessionRegime::PreMarket,
            SessionRegime::PostMarket,
            SessionRegime::OffHours,
        ] {
            assert!(is_passive_leg1_exit_eligible(
                &cfg_default,
                true,
                false,
                regime
            ));
            assert!(should_use_passive_leg1_exit(&cfg_default, eval, regime));
        }

        // Enabled (`true`): UsRth disables both eligibility and passive execution; non-RTH stays active.
        let cfg_rth_off = test_cfg(true, Some(2.5));
        assert!(!is_passive_leg1_exit_eligible(
            &cfg_rth_off,
            true,
            false,
            SessionRegime::UsRth
        ));
        assert!(!should_use_passive_leg1_exit(
            &cfg_rth_off,
            eval,
            SessionRegime::UsRth
        ));
        for non_rth in [
            SessionRegime::PreMarket,
            SessionRegime::PostMarket,
            SessionRegime::OffHours,
        ] {
            assert!(is_passive_leg1_exit_eligible(
                &cfg_rth_off,
                true,
                false,
                non_rth
            ));
            assert!(should_use_passive_leg1_exit(&cfg_rth_off, eval, non_rth));
        }

        // Deep convergence outside US RTH remains passive-eligible (so bypass counter increments)
        // while still bypassing passive ALO into IOC.
        let p_deep = l1_book("100.035", "100.045");
        let deep_eval = PassiveExitEval {
            primary_book: &p_deep,
            ..eval
        };
        assert!(is_passive_leg1_exit_eligible(
            &cfg_rth_off,
            true,
            false,
            SessionRegime::OffHours
        ));
        assert!(!should_use_passive_leg1_exit(
            &cfg_rth_off,
            deep_eval,
            SessionRegime::OffHours
        ));
        // Entries and timed-out exits are never passive-eligible in any regime.
        assert!(!is_passive_leg1_exit_eligible(
            &cfg_rth_off,
            false,
            false,
            SessionRegime::OffHours
        ));
        assert!(!is_passive_leg1_exit_eligible(
            &cfg_rth_off,
            true,
            true,
            SessionRegime::OffHours
        ));
    }
}
