//! Post-step VWAP backfill, hedge fill valuation floor promotion, supervised hedge-fill
//! constraints, and forced-exit SLA hold/halt helpers for [`super::super::PairBasisCoordinator`].

use super::super::{PairBasisCoordinator, metrics};
use super::FillSlice;
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::PairStepOutcome;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Record (for `supervised`) and constrain hedge valuation at `dispatch_ms` for a single
    /// confirmed fill that may have both a decision-time `base` book and a later `supervised`
    /// book, preserving advancing `base -> supervised` pin promotion while preventing a fresher
    /// companion from clobbering an active `unverified_pinned_source`.
    #[allow(clippy::too_many_arguments)]
    pub(in super::super) fn constrain_hedge_fill_with_supervised(
        &mut self,
        leg: LegRole,
        base: (&NormalizedLegBook, metrics::LegQuoteOrder, u64),
        supervised: Option<&(NormalizedLegBook, metrics::LegQuoteOrder, u64)>,
        dispatch_ms: u64,
        fill_confirm_ms: u64,
        fill_px: Option<Decimal>,
        rec_primary_rx: &mut u64,
        rec_hedge_rx: &mut u64,
    ) {
        let Some((sup_book, sup_order, sup_obs_ms)) = supervised else {
            self.book_order.constrain_hedge_valuation_from_fill(
                self.core.config(),
                leg,
                base.0,
                base.1,
                dispatch_ms,
                fill_confirm_ms,
                fill_px,
            );
            return;
        };
        let base_fresh = leg != LegRole::Hedge
            || self
                .book_order
                .is_hedge_book_fresh_at(self.core.config(), base.0, base.1, base.2);
        let sup_fresh = leg != LegRole::Hedge
            || self.book_order.is_hedge_book_fresh_at(
                self.core.config(),
                sup_book,
                *sup_order,
                dispatch_ms,
            );
        if leg == LegRole::Hedge && !base_fresh {
            self.book_order.constrain_hedge_valuation_from_fill(
                self.core.config(),
                leg,
                base.0,
                base.1,
                dispatch_ms,
                fill_confirm_ms,
                fill_px,
            );
        }
        self.book_order.record_traded_book(
            leg,
            sup_book,
            *sup_order,
            *sup_obs_ms,
            rec_primary_rx,
            rec_hedge_rx,
        );
        if leg == LegRole::Hedge && (!sup_fresh || base_fresh) {
            self.book_order.constrain_hedge_valuation_from_fill(
                self.core.config(),
                leg,
                sup_book,
                *sup_order,
                dispatch_ms,
                fill_confirm_ms,
                fill_px,
            );
        }
    }

    pub(in super::super) fn hold_or_forced_exit_halt(
        &mut self,
        reduce_only: bool,
        now_ms: u64,
        reason: String,
    ) -> PairStepOutcome {
        if reduce_only && let Some(halt) = self.core.record_blocked_forced_exit_if_breach(now_ms) {
            self.halt_risk_flatten_allowed();
            return PairStepOutcome::HaltedRisk { reason: halt };
        }
        PairStepOutcome::Hold { reason }
    }

    /// Backfill missing Arcus `/v1/fills` VWAPs ONLY when the post-step portfolio net residual is
    /// `<= dust_qty`, so naked directional delta never waits on telemetry polling.
    pub(in super::super) async fn backfill_paired_vwaps_if_hedged(
        &mut self,
        first: (
            LegRole,
            bool,
            Decimal,
            Decimal,
            Option<&str>,
            Option<Decimal>,
        ),
        second: (LegRole, bool, Decimal, &[FillSlice], Option<Decimal>),
    ) -> (Option<Decimal>, Option<Decimal>) {
        let (f_leg, f_buy, net_f, f_filled, f_oid, f_avg) = first;
        let (s_leg, s_buy, s_filled, s_slices, s_avg) = second;
        let df = if f_buy { net_f } else { -net_f };
        let ds = if s_buy { s_filled } else { -s_filled };
        if (self.core.inv_primary() + self.core.inv_hedge() + df + ds).abs() > self.dust_qty {
            return (f_avg, s_avg);
        }
        let first_px = self
            .backfill_order_fill_vwap(f_leg, f_oid, f_filled, f_avg)
            .await;
        let second_px = self
            .backfill_slice_vwaps(s_leg, s_slices, s_filled, s_avg)
            .await;
        if self.book_order.last_mid.unverified_until_rx_ms > 0 {
            let h_px = if f_leg == LegRole::Hedge {
                first_px
            } else {
                second_px
            };
            if let Some(px) = h_px.and_then(|v| v.to_f64())
                && px.is_finite()
                && px > 0.0
            {
                self.book_order.last_mid.mid_px = self.book_order.last_mid.mid_px.max(px);
            }
        }
        (first_px, second_px)
    }

    pub(super) async fn backfill_slice_vwaps(
        &self,
        leg: LegRole,
        slices: &[FillSlice],
        expected_filled: Decimal,
        current: Option<Decimal>,
    ) -> Option<Decimal> {
        if current.is_some() || slices.is_empty() || expected_filled <= Decimal::ZERO {
            return current;
        }
        let (mut acc_q, mut acc_px) = (Decimal::ZERO, None);
        for (oid, qty, px) in slices {
            let res = self
                .backfill_order_fill_vwap(leg, oid.as_deref(), *qty, *px)
                .await;
            acc_px = metrics::combine_fill_vwap(acc_q, acc_px, *qty, res);
            acc_q += *qty;
            if acc_px.is_none() {
                break;
            }
        }
        (acc_q == expected_filled).then_some(acc_px).flatten()
    }

    pub(in super::super) async fn backfill_order_fill_vwap(
        &self,
        leg: LegRole,
        order_id: Option<&str>,
        filled_qty: Decimal,
        current: Option<Decimal>,
    ) -> Option<Decimal> {
        if current.is_some() || filled_qty <= Decimal::ZERO {
            return current;
        }
        let oid = order_id?;
        match leg {
            LegRole::Primary => self.primary.resolve_order_fill_vwap(oid, filled_qty).await,
            LegRole::Hedge => self.hedge.resolve_order_fill_vwap(oid, filled_qty).await,
        }
    }
}

#[cfg(test)]
mod backfill_slice_tests {
    use super::*;
    use crate::runtime::venue_port::VenueKind;
    use crate::runtime::venue_port::adapters::SimVenuePort;
    use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};

    #[tokio::test]
    async fn backfill_slice_vwaps_requires_full_expected_quantity_match() {
        let p_spec = test_spec(VenueKind::Arcus, "NVDA-USD");
        let h_spec = test_spec(VenueKind::Hyperliquid, "xyz:NVDA");
        let cfg = test_cfg("slice_vwap_check", p_spec.clone(), h_spec.clone());
        let coord = PairBasisCoordinator::new(
            cfg,
            SimVenuePort::new(p_spec, 500.0).unwrap(),
            SimVenuePort::new(h_spec, 500.0).unwrap(),
            500.0,
            739_600,
            None,
        )
        .unwrap();

        let partial_slices: Vec<FillSlice> = vec![
            (
                Some("oid-1".into()),
                Decimal::new(10, 2),
                Some(Decimal::from(100)),
            ),
            (
                Some("oid-2".into()),
                Decimal::new(5, 2),
                Some(Decimal::from(103)),
            ),
        ];
        // Slice sum 0.15 != expected 0.20 -> must fail closed as None instead of returning partial VWAP.
        assert_eq!(
            coord
                .backfill_slice_vwaps(LegRole::Hedge, &partial_slices, Decimal::new(20, 2), None)
                .await,
            None
        );
        // Exact match 0.15 == expected 0.15 -> weighted VWAP = (0.10*100 + 0.05*103) / 0.15 = 101.
        assert_eq!(
            coord
                .backfill_slice_vwaps(LegRole::Hedge, &partial_slices, Decimal::new(15, 2), None)
                .await,
            Some(Decimal::from(101))
        );
        // Zero expected filled or missing price without remote fill record stays None.
        assert_eq!(
            coord
                .backfill_slice_vwaps(LegRole::Hedge, &partial_slices, Decimal::ZERO, None)
                .await,
            None
        );
        let unresolved_slice: Vec<FillSlice> =
            vec![(Some("oid-missing".into()), Decimal::new(10, 2), None)];
        assert_eq!(
            coord
                .backfill_slice_vwaps(LegRole::Hedge, &unresolved_slice, Decimal::new(10, 2), None)
                .await,
            None
        );
    }
}
