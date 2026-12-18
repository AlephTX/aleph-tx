//! Exchange-agnostic exit & residual minimum-notional sizing guards for [`BasisCoreEngine`].
//!
//! Hyperliquid (and comparable perp venues) exempt **full-close** `reduce_only` orders from the
//! `$10` minimum notional rule, but reject **partial** `reduce_only` orders below venue minimum
//! notional (observed live on `NBIS-USD` when `0.13` inventory was trimmed to `0.11` = `$9.34`).

use super::{
    BasisCoreEngine, BasisLegConstraints, Decimal, NormalizedLegBook, ToPrimitive,
    protective_limit, quantize_shared_step_qty,
};

/// Returns `true` ONLY when an explicitly exempted venue receives a strictly step-aligned,
/// exact full-close `reduce_only` order opposing `leg_pos` without flipping sign.
pub(crate) fn is_exempt_full_close_sub_min_size(
    exempt: bool,
    reduce_only: bool,
    is_buy: bool,
    qty: Decimal,
    leg_pos: Decimal,
    step_size: Decimal,
) -> bool {
    if !exempt || !reduce_only || qty <= Decimal::ZERO || step_size <= Decimal::ZERO {
        return false;
    }
    let reduces_pos = (is_buy && leg_pos < Decimal::ZERO) || (!is_buy && leg_pos > Decimal::ZERO);
    reduces_pos && qty == leg_pos.abs() && qty.checked_rem(step_size) == Some(Decimal::ZERO)
}

/// Inputs to [`validate_exit_pair_qty`].
pub(crate) struct ExitSizeValidation<'a> {
    pub(crate) qty: Decimal,
    pub(crate) direction_primary_buy: bool,
    pub(crate) inv_primary: Decimal,
    pub(crate) inv_hedge: Decimal,
    pub(crate) dust_qty: Decimal,
    pub(crate) primary_cons_px: Decimal,
    pub(crate) hedge_cons_px: Decimal,
    pub(crate) constraints: &'a BasisLegConstraints,
}

/// Conservative notional valuation price covering both marketable IOC and passive ALO quotes.
///
/// Using `min(bid_px, touch_px, limit_px)` guarantees that even a passive buy ALO resting at or
/// inside `bid_px` (below `ask_px`) still clears `min_order_notional_usd` on partial exits.
pub(crate) fn conservative_exit_notional_px(
    bid_px: Decimal,
    touch_px: Decimal,
    limit_px: Decimal,
) -> Decimal {
    let base = touch_px.min(limit_px);
    if bid_px > Decimal::ZERO {
        base.min(bid_px)
    } else {
        base
    }
}

/// Validate a quantized paired exit against both normalized books and venue constraints.
#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_exit_pair_books(
    qty: Decimal,
    inv_primary: Decimal,
    inv_hedge: Decimal,
    dust_qty: Decimal,
    primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    direction_primary_buy: bool,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    constraints: &BasisLegConstraints,
) -> Result<(), &'static str> {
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
    validate_exit_pair_qty(ExitSizeValidation {
        qty,
        direction_primary_buy,
        inv_primary,
        inv_hedge,
        dust_qty,
        primary_cons_px: conservative_exit_notional_px(primary.bid_px, p_touch, primary_limit_px),
        hedge_cons_px: conservative_exit_notional_px(hedge.bid_px, h_touch, hedge_limit_px),
        constraints,
    })
}

/// Whether a paired entry size satisfies both venues' minimum lot sizes and minimum notionals.
pub(crate) fn entry_meets_venue_mins(
    qty: Decimal,
    primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    direction_primary_buy: bool,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    constraints: &BasisLegConstraints,
) -> bool {
    if qty <= Decimal::ZERO
        || qty < constraints.primary_min_order_size
        || qty < constraints.hedge_min_order_size
    {
        return false;
    }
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
    let p_ntl = (qty * p_touch.min(primary_limit_px))
        .to_f64()
        .unwrap_or(0.0);
    let h_ntl = (qty * h_touch.min(hedge_limit_px)).to_f64().unwrap_or(0.0);
    p_ntl >= constraints.primary_min_order_notional_usd
        && h_ntl >= constraints.hedge_min_order_notional_usd
}

/// Validate a quantized paired exit size against lot sizes, stranded sub-min-lot remainders, and
/// partial-exit venue minimum notionals while preserving full-close `reduce_only` exemptions.
pub(crate) fn validate_exit_pair_qty(check: ExitSizeValidation<'_>) -> Result<(), &'static str> {
    let p_exempt = is_exempt_full_close_sub_min_size(
        check.constraints.primary_full_close_min_size_exempt,
        true,
        check.direction_primary_buy,
        check.qty,
        check.inv_primary,
        check.constraints.primary_step_size,
    );
    let h_exempt = is_exempt_full_close_sub_min_size(
        check.constraints.hedge_full_close_min_size_exempt,
        true,
        !check.direction_primary_buy,
        check.qty,
        check.inv_hedge,
        check.constraints.hedge_step_size,
    );
    if check.qty <= check.dust_qty
        || (!p_exempt && check.qty < check.constraints.primary_min_order_size)
        || (!h_exempt && check.qty < check.constraints.hedge_min_order_size)
    {
        return Err("thin_exit_book");
    }
    let rem_primary = (check.inv_primary.abs() - check.qty).max(Decimal::ZERO);
    let rem_hedge = (check.inv_hedge.abs() - check.qty).max(Decimal::ZERO);
    let full_primary_close = rem_primary <= check.dust_qty;
    let full_hedge_close = rem_hedge <= check.dust_qty;
    let rem_primary_signed = if check.inv_primary.is_sign_negative() {
        -rem_primary
    } else {
        rem_primary
    };
    let rem_hedge_signed = if check.inv_hedge.is_sign_negative() {
        -rem_hedge
    } else {
        rem_hedge
    };
    let p_rem_exempt = !full_primary_close
        && is_exempt_full_close_sub_min_size(
            check.constraints.primary_full_close_min_size_exempt,
            true,
            check.direction_primary_buy,
            rem_primary,
            rem_primary_signed,
            check.constraints.primary_step_size,
        );
    let h_rem_exempt = !full_hedge_close
        && is_exempt_full_close_sub_min_size(
            check.constraints.hedge_full_close_min_size_exempt,
            true,
            !check.direction_primary_buy,
            rem_hedge,
            rem_hedge_signed,
            check.constraints.hedge_step_size,
        );
    if (!full_primary_close
        && !p_rem_exempt
        && rem_primary < check.constraints.primary_min_order_size)
        || (!full_hedge_close
            && !h_rem_exempt
            && rem_hedge < check.constraints.hedge_min_order_size)
    {
        return Err("thin_exit_book");
    }
    let p_notional_usd = (check.qty * check.primary_cons_px).to_f64().unwrap_or(0.0);
    let h_notional_usd = (check.qty * check.hedge_cons_px).to_f64().unwrap_or(0.0);
    if (!full_primary_close && p_notional_usd < check.constraints.primary_min_order_notional_usd)
        || (!full_hedge_close && h_notional_usd < check.constraints.hedge_min_order_notional_usd)
    {
        return Err("exit_below_venue_min");
    }
    Ok(())
}

/// Whether a single-leg residual order meets venue minimum notional (or fully closes the leg).
pub(crate) fn residual_meets_min_notional(
    qty: Decimal,
    leg_pos: Decimal,
    reduce_only: bool,
    dust_qty: Decimal,
    cons_px: Decimal,
    min_order_notional_usd: f64,
) -> bool {
    let full_close = reduce_only && (leg_pos.abs() - qty <= dust_qty);
    full_close || (qty * cons_px).to_f64().unwrap_or(0.0) >= min_order_notional_usd
}

impl BasisCoreEngine {
    pub(crate) fn validate_exit_qty(
        &self,
        qty: Decimal,
        books: (&NormalizedLegBook, &NormalizedLegBook),
        dir_buy: bool,
        limits: (Decimal, Decimal),
    ) -> Result<(), &'static str> {
        validate_exit_pair_books(
            qty,
            self.inv_primary,
            self.inv_hedge,
            self.dust_qty,
            books.0,
            books.1,
            dir_buy,
            limits.0,
            limits.1,
            &self.constraints,
        )
    }

    pub(crate) fn entry_qty_ok(
        &self,
        qty: Decimal,
        books: (&NormalizedLegBook, &NormalizedLegBook),
        dir_buy: bool,
        limits: (Decimal, Decimal),
    ) -> bool {
        entry_meets_venue_mins(
            qty,
            books.0,
            books.1,
            dir_buy,
            limits.0,
            limits.1,
            &self.constraints,
        )
    }

    pub(super) fn residual_qty_ok(
        &self,
        qty: Decimal,
        leg_pos: Decimal,
        reduce_only: bool,
        cons_px: Decimal,
        min_ntl: f64,
    ) -> bool {
        residual_meets_min_notional(qty, leg_pos, reduce_only, self.dust_qty, cons_px, min_ntl)
    }

    /// Size a paired exit clip reserving `max_order_usd` headroom for conservative Leg-2 repricing
    /// slippage, stepping down cleanly if `leg_capacity` would otherwise strand a sub-min-lot stub.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn size_paired_exit_qty(
        &self,
        direction_primary_buy: bool,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        p_vis: Decimal,
        h_vis: Decimal,
        eff_slippage_bps: f64,
    ) -> Decimal {
        let (p_touch, h_touch) = if direction_primary_buy {
            (primary.ask_px, hedge.bid_px)
        } else {
            (primary.bid_px, hedge.ask_px)
        };
        let cap_slip = self
            .exit_reprice_slippage_bps
            .map_or(eff_slippage_bps, |s| s.max(eff_slippage_bps));
        let p_cap_px = protective_limit(p_touch, direction_primary_buy, cap_slip)
            .unwrap_or(primary_limit_px)
            .max(primary_limit_px)
            .max(p_touch);
        let h_cap_px = protective_limit(h_touch, !direction_primary_buy, cap_slip)
            .unwrap_or(hedge_limit_px)
            .max(hedge_limit_px)
            .max(h_touch);
        let pair_close_abs = self.inv_primary.abs().min(self.inv_hedge.abs());
        let inv_and_vis = pair_close_abs.min(p_vis).min(h_vis);
        let cap_qty = self
            .config
            .leg_capacity(p_cap_px, self.inv_primary, direction_primary_buy, true)
            .min(
                self.config
                    .leg_capacity(h_cap_px, self.inv_hedge, !direction_primary_buy, true),
            );
        let raw_close = inv_and_vis.min(cap_qty);
        if raw_close <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        let mut max_close = quantize_shared_step_qty(
            raw_close,
            self.constraints.primary_step_size,
            self.constraints.hedge_step_size,
        )
        .unwrap_or(Decimal::ZERO);
        // When `max_order_usd` (`cap_qty`) clipped below `inv_and_vis` or a sub-1% unbalanced
        // residual would strand a non-exempt sub-min-lot remainder on either leg, step down ONLY
        // when the stepped clip satisfies partial-exit minimums and leaves legal remainders on
        // both legs (preserving `thin_exit_book` hold on balanced thin visible books).
        let has_sub_adl_imbalance = (self.inv_primary + self.inv_hedge).abs() > self.dust_qty;
        if (cap_qty < inv_and_vis || has_sub_adl_imbalance) && max_close > Decimal::ZERO {
            let p_rem_min = if self.constraints.primary_full_close_min_size_exempt {
                self.constraints.primary_step_size
            } else {
                self.constraints.primary_min_order_size
            };
            let h_rem_min = if self.constraints.hedge_full_close_min_size_exempt {
                self.constraints.hedge_step_size
            } else {
                self.constraints.hedge_min_order_size
            };
            let rem_p = (self.inv_primary.abs() - max_close).max(Decimal::ZERO);
            let rem_h = (self.inv_hedge.abs() - max_close).max(Decimal::ZERO);
            let bad_p = rem_p > self.dust_qty && rem_p < p_rem_min;
            let bad_h = rem_h > self.dust_qty && rem_h < h_rem_min;
            if bad_p || bad_h {
                let mut target = max_close;
                for _ in 0..2 {
                    for (rem_min, leg_abs) in [
                        (p_rem_min, self.inv_primary.abs()),
                        (h_rem_min, self.inv_hedge.abs()),
                    ] {
                        let rem = (leg_abs - target).max(Decimal::ZERO);
                        if rem > self.dust_qty && rem < rem_min && leg_abs > rem_min {
                            target = target.min(leg_abs - rem_min);
                        }
                    }
                }
                let min_partial = self
                    .constraints
                    .primary_min_order_size
                    .max(self.constraints.hedge_min_order_size);
                let stepped = quantize_shared_step_qty(
                    target,
                    self.constraints.primary_step_size,
                    self.constraints.hedge_step_size,
                )
                .unwrap_or(Decimal::ZERO);
                let p_cons_px =
                    conservative_exit_notional_px(primary.bid_px, p_touch, primary_limit_px);
                let h_cons_px =
                    conservative_exit_notional_px(hedge.bid_px, h_touch, hedge_limit_px);
                let p_ntl_ok = (stepped * p_cons_px).to_f64().unwrap_or(0.0)
                    >= self.constraints.primary_min_order_notional_usd;
                let h_ntl_ok = (stepped * h_cons_px).to_f64().unwrap_or(0.0)
                    >= self.constraints.hedge_min_order_notional_usd;
                let final_p_rem = (self.inv_primary.abs() - stepped).max(Decimal::ZERO);
                let final_h_rem = (self.inv_hedge.abs() - stepped).max(Decimal::ZERO);
                let p_rem_ok = final_p_rem <= self.dust_qty || final_p_rem >= p_rem_min;
                let h_rem_ok = final_h_rem <= self.dust_qty || final_h_rem >= h_rem_min;
                if stepped > Decimal::ZERO
                    && stepped < max_close
                    && stepped >= min_partial
                    && p_ntl_ok
                    && h_ntl_ok
                    && p_rem_ok
                    && h_rem_ok
                {
                    max_close = stepped;
                }
            }
        }
        max_close
    }
}

#[cfg(test)]
mod tests {
    use super::super::wp1_shared_fixtures::shared_basis_core_config;
    use super::super::{
        BasisCoreAction, BasisCoreBooksInput, BasisCoreConfig, BasisCoreEngine,
        BasisLegConstraints, NormalizedLegBook, ResidualRecoveryPolicy,
    };
    use crate::daily_loss::DailyLossGuard;
    use crate::exchanges::hyperliquid::{BestBidAsk, ValidatedBook};
    use crate::strategy::arcus_xyz_basis::{
        ArcusBookSnapshot, ArcusXyzBasisConfig, ArcusXyzBasisEngine, BasisAction,
        VenueOrderConstraints,
    };
    use crate::strategy::kalman_basis::SessionRegime;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn core_cfg() -> BasisCoreConfig {
        let mut cfg = shared_basis_core_config();
        cfg.entry_bp = 12.0;
        cfg.exit_bp = 0.0;
        cfg.slippage_bps = 20.0;
        cfg.clip_usd = 20.0;
        cfg.max_notional_usd = 60.0;
        cfg.max_order_usd = 25.0;
        cfg.max_total_notional_usd = 60.0;
        cfg.persist_ms = 0;
        cfg.max_hold_ms = 300_000;
        cfg.max_primary_book_age_ms = 5_000;
        cfg.max_hedge_book_age_ms = 5_000;
        cfg.post_trade_refresh_lock = true;
        cfg
    }

    fn nbis_constraints() -> BasisLegConstraints {
        BasisLegConstraints {
            primary_step_size: d("0.01"),
            primary_min_order_size: d("0.01"),
            primary_min_order_notional_usd: 5.0,
            hedge_step_size: d("0.01"),
            hedge_min_order_size: d("0.01"),
            hedge_min_order_notional_usd: 10.0,
            ..Default::default()
        }
    }

    fn step(
        engine: &mut BasisCoreEngine,
        now_ms: u64,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        daily_loss: &DailyLossGuard,
    ) -> BasisCoreAction {
        engine.on_books(BasisCoreBooksInput {
            now_ms,
            primary,
            hedge,
            daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        })
    }

    #[test]
    fn partial_exit_below_hl_min_notional_holds_instead_of_rejecting_nbis_live_case() {
        let mut engine = BasisCoreEngine::new(core_cfg(), nbis_constraints()).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 150.0, 1_000).unwrap();
        engine.reconcile_positions(d("0.13"), d("-0.13"), 1_000, 1_000, 1_000);

        // Exact live NBIS case: +0.13 / -0.13 @ $84.88, thin primary L1 = 0.11 ($9.34 < $10 HL min).
        let p_thin =
            NormalizedLegBook::from_l1(2_000, 2_000, d("84.88"), d("0.11"), d("84.90"), d("1.0"))
                .unwrap();
        let h_ok =
            NormalizedLegBook::from_l1(2_000, 2_000, d("84.86"), d("1.0"), d("84.88"), d("1.0"))
                .unwrap();
        assert_eq!(
            step(&mut engine, 2_000, &p_thin, &h_ok, &guard),
            BasisCoreAction::Hold {
                reason: "exit_below_venue_min",
            }
        );

        // Once L1/L2 covers full 0.13 close ($11.03), exit dispatches cleanly for full 0.13.
        let p_full =
            NormalizedLegBook::from_l1(2_100, 2_100, d("84.88"), d("0.13"), d("84.90"), d("1.0"))
                .unwrap();
        assert!(matches!(
            step(&mut engine, 2_100, &p_full, &h_ok, &guard),
            BasisCoreAction::ExitPairIoc {
                direction_primary_buy: false,
                qty,
                ..
            } if qty == d("0.13")
        ));
    }

    #[test]
    fn partial_exit_checks_alo_conservative_bid_price_and_allows_full_close_below_min() {
        let mut engine = BasisCoreEngine::new(core_cfg(), nbis_constraints()).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 150.0, 1_000).unwrap();

        // 1. Boundary ALO buy price: ask=83.40 (0.12*83.40=$10.008) but bid=83.20 (0.12*83.20=$9.984 < $10).
        engine.reconcile_positions(d("0.20"), d("-0.20"), 1_000, 1_000, 1_000);
        let p_part =
            NormalizedLegBook::from_l1(2_000, 2_000, d("83.40"), d("0.12"), d("83.42"), d("1.0"))
                .unwrap();
        let h_wide =
            NormalizedLegBook::from_l1(2_000, 2_000, d("83.20"), d("1.0"), d("83.40"), d("1.0"))
                .unwrap();
        assert_eq!(
            step(&mut engine, 2_000, &p_part, &h_wide, &guard),
            BasisCoreAction::Hold {
                reason: "exit_below_venue_min",
            }
        );

        // 2. Full close of small < $10 position (+0.05/-0.05 = $4.24) MUST remain exempt.
        engine.reconcile_positions(d("0.05"), d("-0.05"), 2_500, 2_500, 2_500);
        let p_small =
            NormalizedLegBook::from_l1(3_000, 3_000, d("84.88"), d("0.50"), d("84.90"), d("0.50"))
                .unwrap();
        let h_small =
            NormalizedLegBook::from_l1(3_000, 3_000, d("84.86"), d("0.50"), d("84.88"), d("0.50"))
                .unwrap();
        assert!(matches!(
            step(&mut engine, 3_000, &p_small, &h_small, &guard),
            BasisCoreAction::ExitPairIoc { qty, .. } if qty == d("0.05")
        ));

        // 3. Valid partial exit >= $10 (RKLB -0.70/+0.70 @ $56.58, max_order_usd=$25 -> qty=0.44 = $24.90).
        engine.reconcile_positions(d("-0.70"), d("0.70"), 3_500, 3_500, 3_500);
        let p_rklb =
            NormalizedLegBook::from_l1(4_000, 4_000, d("56.56"), d("5.0"), d("56.58"), d("5.0"))
                .unwrap();
        let h_rklb =
            NormalizedLegBook::from_l1(4_000, 4_000, d("56.58"), d("5.0"), d("56.60"), d("5.0"))
                .unwrap();
        assert!(matches!(
            step(&mut engine, 4_000, &p_rklb, &h_rklb, &guard),
            BasisCoreAction::ExitPairIoc {
                direction_primary_buy: true,
                qty,
                ..
            } if qty == d("0.44")
        ));
    }

    #[test]
    fn partial_exit_blocks_stranded_sub_min_lot_remainder_and_partial_residual_below_min() {
        let mut constraints = nbis_constraints();
        constraints.primary_min_order_size = d("0.05");
        let mut engine = BasisCoreEngine::new(core_cfg(), constraints).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 150.0, 1_000).unwrap();

        // Leaving 0.03 (< 0.05 primary_min_order_size) must hold instead of stranding a stub.
        engine.reconcile_positions(d("0.20"), d("-0.20"), 1_000, 1_000, 1_000);
        let p_stub =
            NormalizedLegBook::from_l1(2_000, 2_000, d("100.00"), d("0.17"), d("100.02"), d("1.0"))
                .unwrap();
        let h_ok =
            NormalizedLegBook::from_l1(2_000, 2_000, d("99.98"), d("1.0"), d("100.00"), d("1.0"))
                .unwrap();
        assert_eq!(
            step(&mut engine, 2_000, &p_stub, &h_ok, &guard),
            BasisCoreAction::Hold {
                reason: "thin_exit_book",
            }
        );

        // Single-leg residual: partial reduce < $10 holds thin_xyz_hedge_book; full close < $10 dispatches.
        let mut res_cfg = core_cfg();
        res_cfg.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
        let mut res_engine = BasisCoreEngine::new(res_cfg, nbis_constraints()).unwrap();
        res_engine.reconcile_positions(Decimal::ZERO, d("-0.20"), 1_000, 1_000, 1_000);
        let p_fresh =
            NormalizedLegBook::from_l1(1_050, 1_050, d("100.00"), d("1.0"), d("100.02"), d("1.0"))
                .unwrap();
        let h_thin =
            NormalizedLegBook::from_l1(1_050, 1_050, d("84.86"), d("1.0"), d("84.88"), d("0.08"))
                .unwrap();
        assert_eq!(
            step(&mut res_engine, 1_050, &p_fresh, &h_thin, &guard),
            BasisCoreAction::Hold {
                reason: "thin_xyz_hedge_book",
            }
        );
        res_engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, 2_400, 2_400, 2_400);
        res_engine.reconcile_positions(Decimal::ZERO, d("-0.05"), 2_500, 2_500, 2_500);
        let p_full =
            NormalizedLegBook::from_l1(2_550, 2_550, d("100.00"), d("1.0"), d("100.02"), d("1.0"))
                .unwrap();
        let h_full =
            NormalizedLegBook::from_l1(2_550, 2_550, d("84.86"), d("1.0"), d("84.88"), d("1.0"))
                .unwrap();
        assert!(matches!(
            step(&mut res_engine, 2_550, &p_full, &h_full, &guard),
            BasisCoreAction::EmergencyReduceHedge {
                is_buy: true,
                qty,
                reduce_only: true,
                ..
            } if qty == d("0.05")
        ));
    }

    #[test]
    fn arcus_xyz_dynamic_cap_and_partial_exit_enforce_venue_min_notional() {
        let cfg: ArcusXyzBasisConfig = toml::from_str(
            r#"
network = "mainnet"
arcus_symbol = "NBIS-USD"
hl_dex = "xyz"
hl_coin = "xyz:NBIS"
entry_bp = 12.0
exit_bp = 0.0
slippage_bps = 30.0
clip_usd = 20.0
max_notional_usd = 60.0
allocated_capital_usd = 150.0
daily_loss_limit_pct = 0.05
canary_max_order_usd = 25.0
canary_max_total_notional_usd = 60.0
persist_ms = 0
poll_interval_ms = 100
max_arcus_book_age_ms = 5000
max_hl_book_age_ms = 5000
require_arcus_cancel_lease = false
arcus_entry_fee_bps = 0.0
arcus_exit_fee_bps = 0.0
hl_entry_fee_bps = 0.0
hl_exit_fee_bps = 0.0
journal_path = "state/test-nbis-journal.ndjson"
daily_loss_state_path = "state/test-nbis-dl.json"
"#,
        )
        .unwrap();
        let mut engine = ArcusXyzBasisEngine::new(cfg).unwrap();
        engine.set_constraints(VenueOrderConstraints {
            arcus_step_size: d("0.01"),
            arcus_min_order_size: d("0.01"),
            arcus_min_order_notional_usd: 5.0,
            hl_sz_decimals: 2,
            hl_min_order_notional_usd: 10.0,
        });
        let guard = DailyLossGuard::open(None, 0.05, 150.0, 1_000).unwrap();

        // 1. Live NBIS partial exit 0.11 ($9.34 < $10) through ArcusXyzBasisEngine holds cleanly.
        engine.reconcile_positions(d("0.13"), d("-0.13"), 1_000, 1_000, 1_000);
        let arc_thin = ArcusBookSnapshot {
            source_ms: 2_000,
            receipt_ms: 2_000,
            bid_px: d("84.88"),
            bid_sz: d("0.11"),
            ask_px: d("84.90"),
            ask_sz: d("1.0"),
        };
        let xyz_ok = ValidatedBook {
            bbo: BestBidAsk {
                coin: "xyz:NBIS".into(),
                timestamp_ms: 2_000,
                bid: d("84.86"),
                bid_size: d("1.0"),
                ask: d("84.88"),
                ask_size: d("1.0"),
            },
            bids: vec![(d("84.86"), d("1.0"))],
            asks: vec![(d("84.88"), d("1.0"))],
        };
        assert_eq!(
            engine.on_books(2_000, &arc_thin, &xyz_ok, 2_000, &guard, true),
            BasisAction::Hold {
                reason: "exit_below_venue_min",
            }
        );

        // 2. Dynamic equity cap shrinking a flat entry to 0.11 ($9.35 < $10) holds instead of rejecting.
        engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, 2_500, 2_500, 2_500);
        engine.set_dynamic_max_notional_usd(Some(9.5));
        let arc_ent = ArcusBookSnapshot {
            source_ms: 3_000,
            receipt_ms: 3_000,
            bid_px: d("84.80"),
            bid_sz: d("2.0"),
            ask_px: d("84.82"),
            ask_sz: d("2.0"),
        };
        let xyz_ent = ValidatedBook {
            bbo: BestBidAsk {
                coin: "xyz:NBIS".into(),
                timestamp_ms: 3_000,
                bid: d("85.10"),
                bid_size: d("2.0"),
                ask: d("85.12"),
                ask_size: d("2.0"),
            },
            bids: vec![(d("85.10"), d("2.0"))],
            asks: vec![(d("85.12"), d("2.0"))],
        };
        assert_eq!(
            engine.on_books(3_000, &arc_ent, &xyz_ent, 3_000, &guard, true),
            BasisAction::Hold {
                reason: "dynamic_equity_cap_reached",
            }
        );
    }

    #[test]
    fn arcus_exempt_paired_exit_does_not_wedge_on_two_clip_capacity_split() {
        // Carbon P1-3 Counterexample: Primary=Arcus (min=0.010, step=0.001, exempt=true),
        // Hedge=TradeXyz (min=0.001, min_notional=10.0, exempt=false), cap=$20.
        // Position +0.015/-0.015 opened at $1,330 rises to $1,350 ($20.25 > $20):
        // Clip 1 exits 0.014 ($18.90 >= $10, leaving 0.001 exact exempt full-close remainder),
        // Clip 2 exits 0.001 cleanly to 0/0 without wedging into invalid stepped=0.005.
        let mut cfg = core_cfg();
        cfg.clip_usd = 20.0;
        cfg.max_order_usd = 20.0;
        cfg.max_notional_usd = 80.0;
        cfg.max_total_notional_usd = 80.0;
        cfg.exit_bp = 0.0;
        cfg.slippage_bps = 8.0;
        let constraints = BasisLegConstraints {
            primary_step_size: d("0.001"),
            primary_min_order_size: d("0.010"),
            primary_min_order_notional_usd: 5.0,
            primary_full_close_min_size_exempt: true,
            hedge_step_size: d("0.001"),
            hedge_min_order_size: d("0.001"),
            hedge_min_order_notional_usd: 10.0,
            hedge_full_close_min_size_exempt: false,
        };
        let mut engine = BasisCoreEngine::new(cfg.clone(), constraints).unwrap();
        engine.set_exit_reprice_slippage_bps(25.0);
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 19_000).unwrap();
        engine.reconcile_positions(d("0.015"), d("-0.015"), 1_000, 1_000, 1_000);
        let p_book = NormalizedLegBook::from_l1(
            2_000,
            2_000,
            d("1350.00"),
            d("1.0"),
            d("1350.10"),
            d("1.0"),
        )
        .unwrap();
        let h_book = NormalizedLegBook::from_l1(
            2_000,
            2_000,
            d("1349.90"),
            d("1.0"),
            d("1350.00"),
            d("1.0"),
        )
        .unwrap();
        match step(&mut engine, 2_000, &p_book, &h_book, &guard) {
            BasisCoreAction::ExitPairIoc { qty, .. } => assert_eq!(qty, d("0.014")),
            other => panic!("expected first exit clip 0.014, got {other:?}"),
        }
        engine.reconcile_positions(d("0.001"), d("-0.001"), 2_000, 2_000, 2_000);
        let p_book2 = NormalizedLegBook::from_l1(
            3_000,
            3_000,
            d("1350.00"),
            d("1.0"),
            d("1350.10"),
            d("1.0"),
        )
        .unwrap();
        let h_book2 = NormalizedLegBook::from_l1(
            3_000,
            3_000,
            d("1349.90"),
            d("1.0"),
            d("1350.00"),
            d("1.0"),
        )
        .unwrap();
        match step(&mut engine, 3_000, &p_book2, &h_book2, &guard) {
            BasisCoreAction::ExitPairIoc { qty, .. } => assert_eq!(qty, d("0.001")),
            other => panic!("expected final full-close clip 0.001, got {other:?}"),
        }

        // Non-exempt TradeXyz x Entropy with inv=0.015, min=0.010, cap=$20 at $1,350:
        // stepped=0.005 < min_partial=0.010 MUST NOT overwrite max_close; cleanly holds.
        let non_exempt = BasisLegConstraints {
            primary_full_close_min_size_exempt: false,
            hedge_min_order_size: d("0.010"),
            ..constraints
        };
        let mut ne = BasisCoreEngine::new(cfg, non_exempt).unwrap();
        ne.set_exit_reprice_slippage_bps(25.0);
        ne.reconcile_positions(d("0.015"), d("-0.015"), 1_000, 1_000, 1_000);
        assert!(matches!(
            step(&mut ne, 2_000, &p_book, &h_book, &guard),
            BasisCoreAction::Hold { .. }
        ));
    }
}
