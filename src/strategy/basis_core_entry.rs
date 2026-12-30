use super::{BasisCoreConfig, BasisCoreEngine, NormalizedLegBook};
use rust_decimal::Decimal;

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
