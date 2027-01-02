use super::{BasisCoreConfig, BasisCoreEngine, BasisLegConstraints, NormalizedLegBook};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

impl BasisCoreEngine {
    /// Returns `true` iff an entry direction is currently arming persistence.
    #[must_use]
    pub fn is_entry_persistence_armed(&self) -> bool {
        self.armed_dir.is_some()
    }
    pub fn last_eff_exit_bp(&self) -> f64 {
        self.last_eff_exit_bp
    }
    pub fn last_imminent_exit_target_bp(&self) -> Option<f64> {
        self.last_imminent_exit_target_bp
    }
    pub fn last_exit_imminent_funding(&self) -> bool {
        self.last_exit_imminent_funding
    }
    pub fn last_exit_cap_rotation(&self) -> bool {
        self.last_exit_cap_rotation
    }
    pub fn last_exit_forces_ioc(&self) -> bool {
        self.last_exit_forces_ioc
    }
}

struct LegBookErrors {
    invalid_book: &'static str,
    invalid_receipt_time: &'static str,
    stale_book: &'static str,
    invalid_source_time: &'static str,
    stale_source_book: &'static str,
}

const PRIMARY_BOOK_ERRORS: LegBookErrors = LegBookErrors {
    invalid_book: "invalid_primary_book",
    invalid_receipt_time: "invalid_primary_receipt_time",
    stale_book: "stale_primary_book",
    invalid_source_time: "invalid_primary_source_time",
    stale_source_book: "stale_primary_source_book",
};

const HEDGE_BOOK_ERRORS: LegBookErrors = LegBookErrors {
    invalid_book: "invalid_hedge_book",
    invalid_receipt_time: "invalid_hedge_receipt_time",
    stale_book: "stale_hedge_book",
    invalid_source_time: "invalid_hedge_source_time",
    stale_source_book: "stale_hedge_source_book",
};

fn leg_quote_problem(book: &NormalizedLegBook, errs: &LegBookErrors) -> Option<&'static str> {
    if book.bid_px <= Decimal::ZERO
        || book.ask_px <= book.bid_px
        || book.bid_sz <= Decimal::ZERO
        || book.ask_sz <= Decimal::ZERO
    {
        return Some(errs.invalid_book);
    }
    None
}

fn leg_receipt_problem(
    now_ms: u64,
    book: &NormalizedLegBook,
    max_age_ms: u64,
    errs: &LegBookErrors,
) -> Option<&'static str> {
    if book.receipt_ms == 0 || book.receipt_ms > now_ms {
        return Some(errs.invalid_receipt_time);
    }
    if now_ms.saturating_sub(book.receipt_ms) > max_age_ms {
        return Some(errs.stale_book);
    }
    None
}

fn leg_source_problem(
    now_ms: u64,
    book: &NormalizedLegBook,
    max_age_ms: u64,
    skew_ms: u64,
    errs: &LegBookErrors,
) -> Option<&'static str> {
    let ref_ms = if book.receipt_ms > 0 {
        now_ms.min(book.receipt_ms)
    } else {
        now_ms
    };
    if book.source_ms == 0 || book.source_ms > ref_ms.saturating_add(skew_ms) {
        return Some(errs.invalid_source_time);
    }
    if now_ms.saturating_sub(book.source_ms) > max_age_ms.saturating_add(skew_ms) {
        return Some(errs.stale_source_book);
    }
    None
}

fn single_leg_book_problem(
    now_ms: u64,
    book: &NormalizedLegBook,
    max_age_ms: u64,
    skew_ms: u64,
    errs: &LegBookErrors,
) -> Option<&'static str> {
    if now_ms == 0 {
        return Some("invalid_eval_time");
    }
    leg_quote_problem(book, errs)
        .or_else(|| leg_receipt_problem(now_ms, book, max_age_ms, errs))
        .or_else(|| leg_source_problem(now_ms, book, max_age_ms, skew_ms, errs))
}

impl NormalizedLegBook {
    /// Overflow-safe midpoint price, conservatively falling back to `ask_px` if `bid + ask`
    /// exceeds `Decimal::MAX`.
    #[must_use]
    pub fn mid_px_upper(&self) -> Decimal {
        self.bid_px
            .checked_add(self.ask_px)
            .map_or(self.ask_px, |sum| sum / Decimal::TWO)
    }
}

impl BasisCoreConfig {
    /// Validate primary and hedge books sharing field-level predicates with
    /// [`BasisCoreConfig::hedge_book_problem`] while preserving multi-error priority order
    /// (eval time -> primary/hedge quotes -> primary/hedge receipt -> primary/hedge source).
    pub fn book_problem(
        &self,
        now_ms: u64,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
    ) -> Option<&'static str> {
        if now_ms == 0 {
            return Some("invalid_eval_time");
        }
        let skew = self.max_venue_clock_skew_ms;
        leg_quote_problem(primary, &PRIMARY_BOOK_ERRORS)
            .or_else(|| leg_quote_problem(hedge, &HEDGE_BOOK_ERRORS))
            .or_else(|| {
                leg_receipt_problem(
                    now_ms,
                    primary,
                    self.max_primary_book_age_ms,
                    &PRIMARY_BOOK_ERRORS,
                )
            })
            .or_else(|| {
                leg_receipt_problem(
                    now_ms,
                    hedge,
                    self.max_hedge_book_age_ms,
                    &HEDGE_BOOK_ERRORS,
                )
            })
            .or_else(|| {
                leg_source_problem(
                    now_ms,
                    primary,
                    self.max_primary_book_age_ms,
                    skew,
                    &PRIMARY_BOOK_ERRORS,
                )
            })
            .or_else(|| {
                leg_source_problem(
                    now_ms,
                    hedge,
                    self.max_hedge_book_age_ms,
                    skew,
                    &HEDGE_BOOK_ERRORS,
                )
            })
    }

    /// Validate primary-leg price/size/receipt/source freshness using the shared field-level
    /// predicates from [`BasisCoreConfig::book_problem`] independently of hedge-leg status.
    pub fn primary_book_problem(
        &self,
        now_ms: u64,
        primary: &NormalizedLegBook,
    ) -> Option<&'static str> {
        single_leg_book_problem(
            now_ms,
            primary,
            self.max_primary_book_age_ms,
            self.max_venue_clock_skew_ms,
            &PRIMARY_BOOK_ERRORS,
        )
    }

    /// Validate hedge-leg price/size/receipt/source freshness using the shared field-level
    /// predicates from [`BasisCoreConfig::book_problem`] so open-position valuation rejects
    /// stale/invalid books independently of primary-leg or cross-stablecoin FX outages.
    pub fn hedge_book_problem(
        &self,
        now_ms: u64,
        hedge: &NormalizedLegBook,
    ) -> Option<&'static str> {
        single_leg_book_problem(
            now_ms,
            hedge,
            self.max_hedge_book_age_ms,
            self.max_venue_clock_skew_ms,
            &HEDGE_BOOK_ERRORS,
        )
    }
}

impl BasisCoreEngine {
    /// Downsize an emitted `EnterPairIoc` action in place to fit within `external_cap_usd`
    /// using the exact same price bounds, shared-grid LCM quantization, and venue minimums.
    /// Returns `false` (fail-closed) when `external_cap_usd` is non-finite/non-positive or
    /// the downsized lot falls below dust / venue minimum size or notional constraints.
    pub(crate) fn downsize_enter_action(
        &self,
        action: &mut super::BasisCoreAction,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        hedge_valuation_floor_px: Option<Decimal>,
        external_cap_usd: f64,
    ) -> bool {
        let super::BasisCoreAction::EnterPairIoc {
            direction_primary_buy,
            qty,
            primary_limit_px,
            hedge_limit_px,
            ..
        } = action
        else {
            return true;
        };
        if !external_cap_usd.is_finite() || external_cap_usd <= 0.0 || *qty <= Decimal::ZERO {
            return false;
        }
        let p_touch = if *direction_primary_buy {
            primary.ask_px
        } else {
            primary.bid_px
        };
        let h_touch = if *direction_primary_buy {
            hedge.bid_px
        } else {
            hedge.ask_px
        };
        let p_bound = p_touch.max(*primary_limit_px);
        let h_floor = hedge
            .mid_px_upper()
            .max(hedge_valuation_floor_px.unwrap_or_default());
        let h_bound = h_touch.max(*hedge_limit_px).max(h_floor);
        let cap_px = p_bound.max(h_bound);
        if cap_px <= Decimal::ZERO {
            return false;
        }
        let Some(cap_dec) = super::decimal_from_f64(external_cap_usd + 1e-6) else {
            return false;
        };
        let raw_qty = (*qty).min(cap_dec / cap_px);
        let next_qty = if raw_qty > Decimal::ZERO {
            super::quantize_shared_step_qty(
                raw_qty,
                self.constraints.primary_step_size,
                self.constraints.hedge_step_size,
            )
            .unwrap_or(Decimal::ZERO)
        } else {
            Decimal::ZERO
        };
        if next_qty <= self.dust_qty
            || next_qty < self.constraints.primary_min_order_size
            || next_qty < self.constraints.hedge_min_order_size
            || !self.entry_qty_ok(
                next_qty,
                (primary, hedge),
                *direction_primary_buy,
                (*primary_limit_px, *hedge_limit_px),
            )
        {
            return false;
        }
        *qty = next_qty;
        true
    }
}

/// Smallest positive multiple of `lcm(primary_step_size, hedge_step_size)` satisfying both
/// venues' minimum lot sizes and minimum notional constraints.
fn ceil_to_shared_step(raw: Decimal, lcm_step: Decimal) -> Option<Decimal> {
    if lcm_step <= Decimal::ZERO || raw <= Decimal::ZERO {
        return None;
    }
    let ratio = raw.checked_div(lcm_step)?;
    let steps = ratio.ceil();
    let qty = steps.checked_mul(lcm_step)?;
    (qty > Decimal::ZERO).then_some(qty.normalize())
}

impl BasisLegConstraints {
    /// Protective upper-bound per-unit price (`max(p_touch, p_lim, p_mid, h_touch, h_lim, h_mid, extra)`),
    /// guaranteeing that any quantized `qty` satisfying `qty * cap_px <= cap_usd + 1e-6` keeps both
    /// limit-price reservations and post-fill mid-price MTM within `cap_usd` per leg.
    pub(crate) fn paired_entry_cap_px(
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        direction_primary_buy: bool,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        extra_px_floor: Option<Decimal>,
    ) -> Decimal {
        let p_touch = if direction_primary_buy {
            primary.ask_px
        } else {
            primary.bid_px
        };
        let h_touch = if direction_primary_buy {
            hedge.bid_px
        } else {
            hedge.ask_px
        };
        let p_bound = p_touch.max(primary_limit_px).max(primary.mid_px_upper());
        let h_bound = h_touch.max(hedge_limit_px).max(hedge.mid_px_upper());
        p_bound.max(h_bound).max(extra_px_floor.unwrap_or_default())
    }

    /// Smallest positive multiple of `lcm(primary_step_size, hedge_step_size)` satisfying both
    /// venues' minimum lot sizes and minimum notional constraints (including optional passive
    /// primary limit floor when `passive_primary_limit_px` is `Some`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn min_executable_paired_entry_qty(
        &self,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        direction_primary_buy: bool,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        passive_primary_limit_px: Option<Decimal>,
    ) -> Option<Decimal> {
        let lcm_step = super::shared_step_lcm(self.primary_step_size, self.hedge_step_size).ok()?;
        if lcm_step <= Decimal::ZERO {
            return None;
        }
        let min_lot = self
            .primary_min_order_size
            .max(self.hedge_min_order_size)
            .max(lcm_step);
        let mut min_qty = ceil_to_shared_step(min_lot, lcm_step)?;
        let p_touch = if direction_primary_buy {
            primary.ask_px
        } else {
            primary.bid_px
        };
        let h_touch = if direction_primary_buy {
            hedge.bid_px
        } else {
            hedge.ask_px
        };
        let mut p_min_px = p_touch.min(primary_limit_px);
        if let Some(pas_px) = passive_primary_limit_px {
            if pas_px <= Decimal::ZERO {
                return None;
            }
            p_min_px = p_min_px.min(pas_px);
        }
        let h_min_px = h_touch.min(hedge_limit_px);
        if p_min_px <= Decimal::ZERO || h_min_px <= Decimal::ZERO {
            return None;
        }
        if self.primary_min_order_notional_usd > 0.0 {
            let min_p = super::decimal_from_f64(self.primary_min_order_notional_usd)?;
            let q_p = ceil_to_shared_step(min_p.checked_div(p_min_px)?, lcm_step)?;
            min_qty = min_qty.max(q_p);
        }
        if self.hedge_min_order_notional_usd > 0.0 {
            let min_h = super::decimal_from_f64(self.hedge_min_order_notional_usd)?;
            let q_h = ceil_to_shared_step(min_h.checked_div(h_min_px)?, lcm_step)?;
            min_qty = min_qty.max(q_h);
        }
        let passes = |q: Decimal| {
            let base_ok = super::exit_sizing::entry_meets_venue_mins(
                q,
                primary,
                hedge,
                direction_primary_buy,
                primary_limit_px,
                hedge_limit_px,
                self,
            );
            let pas_ok = passive_primary_limit_px.is_none_or(|px| {
                q.checked_mul(px)
                    .and_then(|v| v.to_f64())
                    .is_some_and(|n| n.is_finite() && n >= self.primary_min_order_notional_usd)
            });
            base_ok && pas_ok
        };
        if !passes(min_qty) {
            min_qty = min_qty.checked_add(lcm_step)?;
            if !passes(min_qty) {
                return None;
            }
        }
        Some(min_qty)
    }

    /// Exact minimum one-side USD ceiling (`min_qty * cap_px`) needed for
    /// [`BasisLegConstraints::downsize_paired_entry_qty`] to produce a valid shared-grid lot.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn min_executable_paired_entry_notional_usd(
        &self,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        direction_primary_buy: bool,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        extra_px_floor: Option<Decimal>,
        passive_primary_limit_px: Option<Decimal>,
    ) -> Option<f64> {
        let min_qty = self.min_executable_paired_entry_qty(
            primary,
            hedge,
            direction_primary_buy,
            primary_limit_px,
            hedge_limit_px,
            passive_primary_limit_px,
        )?;
        let cap_px = Self::paired_entry_cap_px(
            primary,
            hedge,
            direction_primary_buy,
            primary_limit_px,
            hedge_limit_px,
            extra_px_floor,
        );
        min_qty
            .checked_mul(cap_px)?
            .to_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
    }

    /// Downsize `current_qty` to fit within `external_cap_usd` per leg using shared-grid LCM
    /// quantization, protective upper-bound pricing, and venue minimum checks.
    /// Never upsizes above `current_qty`; returns `None` (fail-closed) when `external_cap_usd`
    /// is non-finite/non-positive or the resulting lot fails dust or venue minimum constraints.
    #[cfg(feature = "legacy-routes")]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn downsize_paired_entry_qty(
        &self,
        current_qty: Decimal,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        direction_primary_buy: bool,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        extra_px_floor: Option<Decimal>,
        passive_primary_limit_px: Option<Decimal>,
        external_cap_usd: f64,
    ) -> Option<Decimal> {
        if !external_cap_usd.is_finite() || external_cap_usd <= 0.0 || current_qty <= Decimal::ZERO
        {
            return None;
        }
        let cap_px = Self::paired_entry_cap_px(
            primary,
            hedge,
            direction_primary_buy,
            primary_limit_px,
            hedge_limit_px,
            extra_px_floor,
        );
        if cap_px <= Decimal::ZERO {
            return None;
        }
        let cap_dec = super::decimal_from_f64(external_cap_usd + 1e-6)?;
        let raw_qty = current_qty.min(cap_dec.checked_div(cap_px)?);
        let next_qty = (raw_qty > Decimal::ZERO)
            .then(|| {
                super::quantize_shared_step_qty(
                    raw_qty,
                    self.primary_step_size,
                    self.hedge_step_size,
                )
                .ok()
            })
            .flatten()?;
        let dust_qty = self.primary_step_size.min(self.hedge_step_size) * Decimal::new(5, 1);
        if next_qty <= dust_qty
            || next_qty < self.primary_min_order_size
            || next_qty < self.hedge_min_order_size
            || !super::exit_sizing::entry_meets_venue_mins(
                next_qty,
                primary,
                hedge,
                direction_primary_buy,
                primary_limit_px,
                hedge_limit_px,
                self,
            )
        {
            return None;
        }
        if let Some(pas_px) = passive_primary_limit_px {
            let pas_ntl = next_qty.checked_mul(pas_px).and_then(|v| v.to_f64())?;
            if !pas_ntl.is_finite() || pas_ntl < self.primary_min_order_notional_usd {
                return None;
            }
        }
        Some(next_qty)
    }
}

impl BasisCoreEngine {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_voluntary_exit_override_flags(
        &mut self,
        mandatory_exit: bool,
        eff_exit_bp: f64,
        pre_rotation_exit_bp: f64,
        imminent_target_bp: Option<f64>,
        rotation_override: Option<crate::strategy::basis_rotation::RotationExitOverride>,
        close_edge_bp: f64,
        direction_primary_buy: bool,
        books: (&NormalizedLegBook, &NormalizedLegBook),
        limits: (Decimal, Decimal),
        max_close: Decimal,
    ) {
        if mandatory_exit || (imminent_target_bp.is_none() && rotation_override.is_none()) {
            return;
        }
        let vwap_bp = super::exit_sizing::l2::pair_crossing_vwap_edge_bps(
            books.0,
            books.1,
            direction_primary_buy,
            limits.0,
            limits.1,
            max_close,
        );
        if let Some(t) = imminent_target_bp
            && close_edge_bp >= t
            && vwap_bp.is_some_and(|v| v >= t)
        {
            self.last_eff_exit_bp = eff_exit_bp.max(t);
            self.last_exit_imminent_funding = true;
            self.last_exit_forces_ioc = self.config.funding_settlement.imminent_exit.force_ioc;
            self.counters.imminent_funding_exits_emitted += 1;
            return;
        }
        if let Some(ov) = rotation_override {
            let naturally_exiting = close_edge_bp >= pre_rotation_exit_bp
                && vwap_bp.is_some_and(|v| v >= pre_rotation_exit_bp);
            if !naturally_exiting
                && close_edge_bp >= ov.target_exit_bp
                && vwap_bp.is_some_and(|v| v >= ov.target_exit_bp)
            {
                self.last_eff_exit_bp = eff_exit_bp.max(ov.target_exit_bp);
                self.last_exit_cap_rotation = true;
                self.last_exit_forces_ioc = ov.force_ioc;
                self.counters.cap_rotation_exits_emitted += 1;
            }
        }
    }
    pub(crate) fn rollback_undispatched_voluntary_exit_override(&mut self) {
        let c = &mut self.counters;
        if std::mem::take(&mut self.last_exit_imminent_funding) {
            c.imminent_funding_exits_emitted = c.imminent_funding_exits_emitted.saturating_sub(1);
        }
        if std::mem::take(&mut self.last_exit_cap_rotation) {
            c.cap_rotation_exits_emitted = c.cap_rotation_exits_emitted.saturating_sub(1);
        }
        self.last_exit_forces_ioc = false;
    }

    /// Read-only post-trade dual-book refresh readiness check for ordered quotes.
    #[must_use]
    pub fn entry_refresh_ready(&self, primary_rx_ms: u64, hedge_rx_ms: u64) -> bool {
        self.dual_refresh_ok(primary_rx_ms, hedge_rx_ms, true)
    }

    pub(super) fn check_entry_persistence(
        &mut self,
        now_ms: u64,
        direction: i8,
        persist_ms: u64,
        block_reason: Option<&'static str>,
    ) -> Result<(), &'static str> {
        if let Some(reason) = block_reason {
            return Err(reason);
        }
        if persist_ms == 0 {
            return Ok(());
        }
        if self.armed_dir != Some(direction) {
            if self.armed_dir.is_some() {
                self.counters.persist_reset_count += 1;
            }
            self.armed_dir = Some(direction);
            self.armed_since_ms = now_ms;
            return Err("persistence_arming");
        }
        if now_ms.saturating_sub(self.armed_since_ms) < persist_ms {
            return Err("persistence_waiting");
        }
        Ok(())
    }

    /// Return `((min_ts, min_mid), (max_ts, max_mid))` across `hedge_mid_history` inside the
    /// active toxicity `jump_window_ms` ending at `now_ms`, retaining the most recent timestamp
    /// achieving each extremum for exact causal window checks during pre-dispatch revalidation.
    #[must_use]
    pub(crate) fn hedge_mid_window_extrema(&self, now_ms: u64) -> Option<((u64, f64), (u64, f64))> {
        let tg = &self.config.toxicity_guard;
        if !tg.enabled || tg.jump_window_ms == 0 || tg.max_hedge_abs_move_bps <= 0.0 {
            return None;
        }
        let cutoff = now_ms.saturating_sub(tg.jump_window_ms);
        let mut min_pt: Option<(u64, f64)> = None;
        let mut max_pt: Option<(u64, f64)> = None;
        for &(ts, v) in &self.hedge_mid_history {
            if ts < cutoff || ts > now_ms || !v.is_finite() || v <= 0.0 {
                continue;
            }
            if min_pt.is_none_or(|(prev_ts, prev_v)| v < prev_v || (v == prev_v && ts >= prev_ts)) {
                min_pt = Some((ts, v));
            }
            if max_pt.is_none_or(|(prev_ts, prev_v)| v > prev_v || (v == prev_v && ts >= prev_ts)) {
                max_pt = Some((ts, v));
            }
        }
        min_pt.zip(max_pt)
    }

    pub(super) fn resolve_no_entry_dir_hold(
        &mut self,
        outer_entry_blocked: bool,
        entry_block_reason: Option<&'static str>,
        leung_li_hit: bool,
        funding_blocked: bool,
        kalman_blocked: bool,
    ) -> super::BasisCoreAction {
        self.reset_persist();
        if outer_entry_blocked
            && (leung_li_hit || funding_blocked || kalman_blocked)
            && let Some(reason) = entry_block_reason
        {
            return super::BasisCoreAction::Hold { reason };
        }
        if leung_li_hit {
            self.counters.leung_li_blocked += 1;
        }
        super::BasisCoreAction::Hold {
            reason: if leung_li_hit {
                "leung_li_structural_cap"
            } else if funding_blocked {
                "funding_blackout_adverse_carry"
            } else if kalman_blocked {
                "kalman_ou_entry_blocked"
            } else {
                "below_entry_threshold"
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::basis_core::BasisCoreConfig;

    fn sample_book(ts: u64) -> NormalizedLegBook {
        NormalizedLegBook::from_l1(
            ts,
            ts,
            Decimal::new(10000, 2),
            Decimal::TEN,
            Decimal::new(10002, 2),
            Decimal::TEN,
        )
        .unwrap()
    }

    #[test]
    fn book_problem_preserves_multi_error_priority_and_matches_hedge_book_problem() {
        let cfg = BasisCoreConfig {
            primary_venue_id: "arcus".to_owned(),
            hedge_venue_id: "tradexyz".to_owned(),
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 20.0,
            max_notional_usd: 20.0,
            max_order_usd: 20.0,
            max_total_notional_usd: 20.0,
            ladder_floor_frac: 1.0,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 60_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 250,
            slippage_bps: 10.0,
            max_oracle_divergence_bps: 0.0,
            require_reference_oracle_for_entry: false,
            residual_policy: Default::default(),
            adl_delta_breaker: Default::default(),
            kalman_basis: None,
            funding_settlement: Default::default(),
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.0,
            primary_exit_fee_bps: 0.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 0.5,
            session_bands: None,
            toxicity_guard: Default::default(),
        };
        const T: u64 = 1_780_000_000_000;
        let ok = sample_book(T);
        let bad_quote = NormalizedLegBook {
            bid_px: Decimal::ZERO,
            ..ok.clone()
        };
        let stale_rx = NormalizedLegBook {
            receipt_ms: T - 6_000,
            ..ok.clone()
        };
        let future_rx = NormalizedLegBook {
            receipt_ms: T + 1,
            ..ok.clone()
        };
        let stale_src = NormalizedLegBook {
            source_ms: T - 6_000,
            ..ok.clone()
        };
        let future_src = NormalizedLegBook {
            source_ms: T + 300,
            ..ok.clone()
        };
        assert_eq!(
            cfg.book_problem(0, &bad_quote, &bad_quote),
            Some("invalid_eval_time")
        );
        assert_eq!(
            cfg.book_problem(T, &bad_quote, &bad_quote),
            Some("invalid_primary_book")
        );
        assert_eq!(
            cfg.book_problem(T, &stale_rx, &bad_quote),
            Some("invalid_hedge_book")
        );
        assert_eq!(
            cfg.book_problem(T, &stale_rx, &future_rx),
            Some("stale_primary_book")
        );
        assert_eq!(
            cfg.book_problem(T, &stale_src, &stale_rx),
            Some("stale_hedge_book")
        );
        assert_eq!(
            cfg.book_problem(T, &stale_src, &future_src),
            Some("stale_primary_source_book")
        );
        assert_eq!(
            cfg.book_problem(T, &ok, &future_src),
            Some("invalid_hedge_source_time")
        );
        for h in [
            &ok,
            &bad_quote,
            &stale_rx,
            &future_rx,
            &stale_src,
            &future_src,
        ] {
            assert_eq!(cfg.hedge_book_problem(T, h), cfg.book_problem(T, &ok, h));
        }
        assert_eq!(cfg.hedge_book_problem(0, &ok), Some("invalid_eval_time"));
    }

    #[test]
    fn mid_px_upper_handles_extreme_decimal_without_overflow_panic() {
        let normal = sample_book(10_000);
        assert_eq!(normal.mid_px_upper(), Decimal::new(10001, 2));
        let huge_bid = Decimal::from_i128_with_scale(45_100_000_000_000_000_000_000_000_000, 0);
        let huge_ask = Decimal::from_i128_with_scale(45_101_000_000_000_000_000_000_000_000, 0);
        assert!(huge_bid.checked_add(huge_ask).is_none());
        let extreme = NormalizedLegBook::from_l1(
            10_000,
            10_000,
            huge_bid,
            Decimal::TEN,
            huge_ask,
            Decimal::TEN,
        )
        .unwrap();
        assert_eq!(extreme.mid_px_upper(), huge_ask);
    }
}
