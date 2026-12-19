//! Execution & fail-closed shutdown coordinator for [`super::PairBasisConfig`].

#[path = "pair_basis_entry.rs"]
pub(crate) mod entry;
#[path = "pair_basis_leg2.rs"]
mod leg2;
#[path = "pair_basis_metrics.rs"]
pub(super) mod metrics;
#[path = "pair_basis_paired.rs"]
mod paired;
#[path = "pair_basis_shutdown.rs"]
mod shutdown;
pub(crate) use shutdown::fresh_monotonic_fence;

use super::ids::{OrderIdentityScope, OrderNamespace, OrderPurpose};
use super::{FxQuote, PairBasisConfig, PairBasisMetrics, PairStepOutcome, scale_book_prices};
use crate::daily_loss::{DailyLossGuard, DailyLossSnapshot};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, PairCapabilityAudit, VenueAccountState, VenueOrderReq,
    VenueOrderResult, VenuePort,
};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine, BasisMarketContext,
};
use crate::strategy::kalman_basis::SessionRegime;
use aleph_domain::Clock;
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::path::PathBuf;

const FX_ENTRY_HOLD_REASON: &str = "cross_stablecoin_fx_blocked";

/// Exchange-agnostic paired-venue basis coordinator.
pub struct PairBasisCoordinator<P: VenuePort, H: VenuePort> {
    pub(super) cfg: PairBasisConfig,
    audit: PairCapabilityAudit,
    pub(super) core: BasisCoreEngine,
    daily_loss: DailyLossGuard,
    portfolio_managed_daily_loss: bool,
    journal: Option<ExecutionJournal>,
    pub(super) primary: P,
    pub(super) hedge: H,
    dust_qty: Decimal,
    namespace: OrderNamespace,
    seq_counter: u64,
    halted: bool,
    pub(super) pending_position_confirmation: bool,
    pub(super) pending_reconcile_verification: bool,
    entry_cooldown_until_ms: u64,
    pub(super) book_order: metrics::BookOrderState,
    metrics: PairBasisMetrics,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub fn new(
        cfg: PairBasisConfig,
        primary: P,
        hedge: H,
        initial_equity_usd: f64,
        today_utc_day: i32,
        journal: Option<ExecutionJournal>,
    ) -> Result<Self> {
        Self::new_with_daily_loss_path(
            cfg,
            primary,
            hedge,
            initial_equity_usd,
            today_utc_day,
            journal,
            None,
        )
    }

    pub fn new_with_daily_loss_path(
        cfg: PairBasisConfig,
        primary: P,
        hedge: H,
        initial_equity_usd: f64,
        today_utc_day: i32,
        journal: Option<ExecutionJournal>,
        daily_loss_path: Option<PathBuf>,
    ) -> Result<Self> {
        Self::new_inner(
            cfg,
            primary,
            hedge,
            initial_equity_usd,
            today_utc_day,
            journal,
            daily_loss_path,
            None,
        )
    }

    /// Construct a slot coordinator managed by a portfolio-level deduplicated [`DailyLossGuard`].
    ///
    /// Skips per-slot 2-venue daily-loss halts during `reconcile_from_venues` so cross-venue hedged
    /// PnL moves on shared venues never false-trip a sibling slot while the net portfolio is healthy.
    pub fn new_for_portfolio(
        cfg: PairBasisConfig,
        primary: P,
        hedge: H,
        initial_equity_usd: f64,
        today_utc_day: i32,
        journal: Option<ExecutionJournal>,
        scope: OrderIdentityScope<'_>,
    ) -> Result<Self> {
        Self::new_inner(
            cfg,
            primary,
            hedge,
            initial_equity_usd,
            today_utc_day,
            journal,
            None,
            Some(scope),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_inner(
        mut cfg: PairBasisConfig,
        primary: P,
        hedge: H,
        initial_equity_usd: f64,
        today_utc_day: i32,
        journal: Option<ExecutionJournal>,
        daily_loss_path: Option<PathBuf>,
        portfolio: Option<OrderIdentityScope<'_>>,
    ) -> Result<Self> {
        // Sync live exchange sizing metadata from connected VenuePorts so coarse TOML defaults
        // can never generate cross-venue precision-mismatch stubs.
        for (dst, src) in [
            (&mut cfg.primary, primary.spec()),
            (&mut cfg.hedge, hedge.spec()),
        ] {
            if src.step_size > Decimal::ZERO {
                dst.step_size = dst.step_size.max(src.step_size);
            }
            if src.min_order_size > Decimal::ZERO {
                dst.min_order_size = dst.min_order_size.max(src.min_order_size);
            }
            dst.min_order_size = dst.min_order_size.max(dst.step_size);
            if src.min_order_notional_usd.is_finite() && src.min_order_notional_usd > 0.0 {
                dst.min_order_notional_usd =
                    dst.min_order_notional_usd.max(src.min_order_notional_usd);
            }
        }
        let audit = cfg.validate()?;
        let core_cfg = cfg.to_basis_core_config();
        let constraints = cfg.to_leg_constraints()?;
        let dust_qty = constraints
            .primary_step_size
            .min(constraints.hedge_step_size)
            * Decimal::new(5, 1);
        let mut core = BasisCoreEngine::new(core_cfg, constraints)?;
        core.set_exit_reprice_slippage_bps(cfg.orphan_unwind_slippage_bps);
        let daily_loss = DailyLossGuard::open(
            daily_loss_path,
            cfg.daily_loss_limit_pct,
            initial_equity_usd,
            today_utc_day,
        )?;
        Ok(Self {
            namespace: portfolio
                .unwrap_or_else(OrderIdentityScope::single)
                .namespace(&cfg),
            cfg,
            audit,
            core,
            daily_loss,
            portfolio_managed_daily_loss: portfolio.is_some(),
            journal,
            primary,
            hedge,
            dust_qty,
            seq_counter: 0,
            halted: false,
            pending_position_confirmation: false,
            pending_reconcile_verification: false,
            entry_cooldown_until_ms: 0,
            book_order: metrics::BookOrderState::default(),
            metrics: PairBasisMetrics::default(),
        })
    }

    pub fn config(&self) -> &PairBasisConfig {
        &self.cfg
    }

    pub(crate) fn session_venue(&self) -> String {
        self.namespace.session_venue([&self.primary, &self.hedge])
    }

    /// Startup may only touch the journal before the first order ID is allocated.
    pub(crate) fn undispatched_journal(
        &mut self,
    ) -> Result<(&PairBasisConfig, &mut ExecutionJournal)> {
        ensure!(self.seq_counter == 0, "pair has already dispatched");
        let journal = self.journal.as_mut().context("missing pair journal")?;
        ensure!(journal.unresolved_count() == 0, "pending pair intents");
        Ok((&self.cfg, journal))
    }

    pub fn audit(&self) -> &PairCapabilityAudit {
        &self.audit
    }

    pub fn resolved_first_leg(&self) -> LegRole {
        self.cfg
            .first_leg_override
            .unwrap_or(self.audit.recommended_first_leg)
    }

    pub fn metrics(&self) -> &PairBasisMetrics {
        &self.metrics
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }

    pub fn has_pending_position_confirmation(&self) -> bool {
        self.pending_position_confirmation || self.pending_reconcile_verification
    }

    pub fn confirmed_unplanned_residual_since_ms(&self) -> Option<u64> {
        (!self.pending_position_confirmation)
            .then(|| self.core.active_adl_sla_since_ms())
            .flatten()
    }

    pub fn primary_port(&self) -> &P {
        &self.primary
    }

    pub fn hedge_port(&self) -> &H {
        &self.hedge
    }

    pub fn core(&self) -> &BasisCoreEngine {
        &self.core
    }

    pub fn daily_loss_snapshot(&self) -> DailyLossSnapshot {
        self.daily_loss.snapshot()
    }

    pub fn effective_exit_bp(&self, now_ms: u64) -> f64 {
        match self.core.entry_open_ms() {
            Some(open_ms) => self.cfg.effective_exit_bp(now_ms.saturating_sub(open_ms)),
            None => self.cfg.exit_bp,
        }
    }

    pub fn has_open_position(&self) -> bool {
        !self.core.inv_primary().is_zero() || !self.core.inv_hedge().is_zero()
    }

    pub fn open_valuation_valid_window(&self) -> Option<(u64, u64)> {
        if self.has_pending_position_confirmation() {
            return None;
        }
        if !self.has_open_position() {
            return Some((0, u64::MAX));
        }
        self.book_order.last_mid.valid_window(self.core.config())
    }

    pub(crate) fn slot_valuation(&self) -> entry::SlotValuation {
        entry::SlotValuation {
            open_notional_usd: self.open_notional_usd(),
            valid_window: self.open_valuation_valid_window(),
        }
    }

    /// Current gross open notional (USD) on this pair estimated at the latest trusted hedge mid.
    pub fn open_notional_usd(&self) -> f64 {
        let max_qty = self
            .core
            .inv_primary()
            .abs()
            .max(self.core.inv_hedge().abs())
            .to_f64()
            .unwrap_or(0.0);
        if max_qty > 0.0
            && self.book_order.last_mid.mid_px.is_finite()
            && self.book_order.last_mid.mid_px > 0.0
        {
            max_qty * self.book_order.last_mid.mid_px
        } else {
            0.0
        }
    }

    pub async fn reconcile_from_venues(
        &mut self,
        now_ms: u64,
    ) -> Result<(VenueAccountState, VenueAccountState)> {
        self.reconcile_from_venues_sampled(|| now_ms).await
    }

    /// Execute one decision tick using fresh books from both exchange-agnostic ports.
    pub async fn step(
        &mut self,
        now_ms: u64,
        fx_quote: Option<FxQuote>,
        regime: SessionRegime,
    ) -> Result<PairStepOutcome> {
        self.step_with_entry_gate(now_ms, fx_quote, regime, true)
            .await
    }

    /// Execute one decision tick while optionally blocking new entries (e.g. shared portfolio
    /// notional cap) without leaking `in_flight` or impeding exits/emergency reduces.
    pub async fn step_with_entry_gate(
        &mut self,
        now_ms: u64,
        fx_quote: Option<FxQuote>,
        regime: SessionRegime,
        allow_new_entry: bool,
    ) -> Result<PairStepOutcome> {
        self.step_sampled(
            &leg2::FixedUnixClock(now_ms),
            &mut |_| entry::Inputs {
                now_ms,
                regime,
                fx: fx_quote,
            },
            &mut |_, _| (!allow_new_entry).then_some("portfolio_notional_cap"),
        )
        .await
    }

    async fn step_sampled(
        &mut self,
        clock: &impl Clock,
        sample: &mut (impl FnMut(&PairCapabilityAudit) -> entry::Inputs + Send),
        check_blocked: &mut (impl FnMut(u64, entry::SlotValuation) -> Option<&'static str> + Send),
    ) -> Result<PairStepOutcome> {
        self.metrics.ticks += 1;
        if self.halted {
            return Ok(PairStepOutcome::HaltedRisk {
                reason: "coordinator_halted".to_owned(),
            });
        }

        let (raw_primary, hedge_book, fetch_ms, fetch_floor_ms) =
            match self.fetch_books_or_single_leg_rescue(clock, sample).await? {
                entry::BookFetchOutcome::Both(p, h, fms, floor) => (p, h, fms, floor),
                entry::BookFetchOutcome::Early(out) => return Ok(out),
            };

        let mut decision = sample(&self.audit);
        let now_ms = decision.now_ms.max(fetch_floor_ms);
        // Preserve NTP step-back detection for new entries without false rejects on FixedUnixClock.
        decision.now_ms = decision.now_ms.max(fetch_ms);
        let entry::Inputs {
            regime,
            fx: fx_quote,
            ..
        } = decision;
        let entry::ReadyPrimaryBook {
            scale: primary_price_scale,
            fx_entry_blocked_reason,
            eval_primary,
            corrupt_fx_fallback,
        } = match self.resolve_eval_primary_with_residual_guard(now_ms, fx_quote, &raw_primary)? {
            entry::ResolvedPrimaryBook::Ready(ready) => ready,
            entry::ResolvedPrimaryBook::Early(early) => return Ok(early),
        };
        let admission = metrics::admit_raw_books(
            self.core.config(),
            now_ms,
            &raw_primary,
            &hedge_book,
            &mut self.book_order,
        );

        metrics::record_trusted_book_observation(
            self.core.config(),
            now_ms,
            &eval_primary,
            &hedge_book,
            admission.entry_block_reason.is_none(),
            fx_entry_blocked_reason.is_none(),
            &mut self.metrics,
        );
        let slot_valuation = self.slot_valuation();
        let fx_block_reason = fx_entry_blocked_reason
            .as_ref()
            .map(|_| FX_ENTRY_HOLD_REASON);
        let entry_block_reason = if self.has_pending_position_confirmation() {
            Some("pending_position_confirmation")
        } else {
            fx_block_reason
        };

        let effective_exit_bp = self.effective_exit_bp(now_ms);
        self.core.set_exit_bp(effective_exit_bp);
        let hedge_valuation_floor_px =
            metrics::hedge_valuation_floor_px(&hedge_book, self.book_order.last_mid.mid_px);
        let action = self.core.on_books_with_context(
            BasisCoreBooksInput {
                now_ms,
                primary: &eval_primary,
                hedge: &hedge_book,
                daily_loss: &self.daily_loss,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime,
            },
            BasisMarketContext {
                entry_block_reason,
                quote_block_reason: admission.entry_block_reason,
                exit_refresh_quotes_ordered: admission.exit_refresh_quotes_ordered,
                hedge_quote_blocked: admission.hedge_quote_blocked,
                primary_entry_receipt_ms: admission.primary_effective_receipt_ms,
                hedge_entry_receipt_ms: admission.hedge_effective_receipt_ms,
                hedge_valuation_floor_px,
                corrupt_fx_fallback,
                ..BasisMarketContext::default()
            },
        );

        if matches!(
            action,
            BasisCoreAction::EnterPairIoc { .. }
                | BasisCoreAction::Hold {
                    reason: FX_ENTRY_HOLD_REASON
                }
        ) {
            if let Some(reason) = check_blocked(now_ms, slot_valuation) {
                self.core.clear_undispatched_in_flight();
                return Ok(PairStepOutcome::Hold {
                    reason: reason.to_owned(),
                });
            }
            if now_ms < self.entry_cooldown_until_ms {
                self.core.clear_undispatched_in_flight();
                self.metrics.cooldown_blocks += 1;
                return Ok(PairStepOutcome::Hold {
                    reason: "orphan_unwind_cooldown".to_owned(),
                });
            }
        }
        match action {
            BasisCoreAction::Hold {
                reason: FX_ENTRY_HOLD_REASON,
            } => {
                self.metrics.fx_blocks += 1;
                Ok(PairStepOutcome::Hold {
                    reason: fx_entry_blocked_reason
                        .unwrap_or_else(|| FX_ENTRY_HOLD_REASON.to_owned()),
                })
            }
            BasisCoreAction::Hold { reason } => Ok(PairStepOutcome::Hold {
                reason: reason.to_owned(),
            }),
            BasisCoreAction::HaltAndFlatten { reason, .. } => {
                self.halted = true;
                Ok(PairStepOutcome::HaltedRisk { reason })
            }
            BasisCoreAction::EmergencyReducePrimary {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                let other_rx = (admission.hedge_order != metrics::LegQuoteOrder::InvalidBook)
                    .then_some(hedge_book.receipt_ms);
                self.execute_single_reduce(
                    LegRole::Primary,
                    is_buy,
                    qty,
                    limit_price / primary_price_scale,
                    primary_price_scale,
                    &raw_primary,
                    admission.primary_order,
                    other_rx,
                    now_ms,
                    clock,
                )
                .await
            }
            BasisCoreAction::EmergencyReduceHedge {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                let other_rx = (admission.primary_order != metrics::LegQuoteOrder::InvalidBook)
                    .then_some(raw_primary.receipt_ms);
                self.execute_single_reduce(
                    LegRole::Hedge,
                    is_buy,
                    qty,
                    limit_price,
                    Decimal::ONE,
                    &hedge_book,
                    admission.hedge_order,
                    other_rx,
                    now_ms,
                    clock,
                )
                .await
            }
            BasisCoreAction::EnterPairIoc {
                direction_primary_buy,
                qty,
                primary_limit_px,
                hedge_limit_px,
                raw_edge_bp,
                req_edge_bp,
                ..
            } => {
                self.metrics.signals_enter += 1;
                if self.cfg.dry_run {
                    self.core.clear_undispatched_in_flight();
                    return Ok(PairStepOutcome::ShadowSignal {
                        action_kind: "enter_pair_ioc",
                        raw_edge_bp: Some(raw_edge_bp),
                        req_edge_bp: Some(req_edge_bp),
                        qty: Some(qty),
                    });
                }
                let out = self
                    .execute_paired_order(
                        "enter",
                        direction_primary_buy,
                        qty,
                        primary_limit_px / primary_price_scale,
                        hedge_limit_px,
                        false,
                        false,
                        primary_price_scale,
                        &raw_primary,
                        &eval_primary,
                        &hedge_book,
                        admission,
                        now_ms,
                        decision.regime,
                        clock,
                        Some(entry::Guard {
                            decision,
                            slot_valuation,
                            sample,
                            check_blocked,
                            primary: &eval_primary,
                            hedge: &hedge_book,
                            admission,
                        }),
                    )
                    .await?;
                if matches!(out, PairStepOutcome::PairedExecuted { .. }) {
                    self.metrics.executed_entries += 1;
                }
                Ok(out)
            }
            BasisCoreAction::ExitPairIoc {
                direction_primary_buy,
                qty,
                primary_limit_px,
                hedge_limit_px,
                timed_out,
            } => {
                let hold_ms = self
                    .core
                    .entry_open_ms()
                    .map_or(0, |open_ms| now_ms.saturating_sub(open_ms));
                let hard_timeout_cap_ms = self.cfg.max_hold_ms.saturating_mul(2);
                if timed_out
                    && !self.core.is_emergency_adl_delta_breach()
                    && hold_ms < hard_timeout_cap_ms
                    && let Some(min_timeout_edge_bp) = self.cfg.timeout_exit_min_edge_bp
                {
                    let first_leg = self.resolved_first_leg();
                    let first_buy = match first_leg {
                        LegRole::Primary => direction_primary_buy,
                        LegRole::Hedge => !direction_primary_buy,
                    };
                    let l2_edge_bp = metrics::l2_crossing_exit_edge_bps(metrics::PassiveExitEval {
                        first_leg,
                        first_buy,
                        reduce_only: true,
                        timed_out: true,
                        qty,
                        primary_book: &raw_primary,
                        hedge_book: &hedge_book,
                        primary_limit_px: primary_limit_px / primary_price_scale,
                        hedge_limit_px,
                        primary_price_scale,
                    });
                    if l2_edge_bp.is_none_or(|edge| edge < min_timeout_edge_bp) {
                        self.clear_in_flight_no_fill(now_ms);
                        self.metrics.timeout_exit_deferrals += 1;
                        return Ok(PairStepOutcome::Hold {
                            reason: "timeout_exit_spread_too_wide".to_owned(),
                        });
                    }
                }
                self.metrics.signals_exit += 1;
                if self.cfg.dry_run {
                    self.clear_in_flight_no_fill(now_ms);
                    return Ok(PairStepOutcome::ShadowSignal {
                        action_kind: "exit_pair_ioc",
                        raw_edge_bp: None,
                        req_edge_bp: None,
                        qty: Some(qty),
                    });
                }
                let out = self
                    .execute_paired_order(
                        "exit",
                        direction_primary_buy,
                        qty,
                        primary_limit_px / primary_price_scale,
                        hedge_limit_px,
                        true,
                        timed_out,
                        primary_price_scale,
                        &raw_primary,
                        &eval_primary,
                        &hedge_book,
                        admission,
                        now_ms,
                        decision.regime,
                        clock,
                        None,
                    )
                    .await?;
                if matches!(out, PairStepOutcome::PairedExecuted { .. }) {
                    self.metrics.executed_exits += 1;
                }
                Ok(out)
            }
        }
    }

    pub(super) fn clear_in_flight_no_fill(&mut self, now_ms: u64) {
        self.core
            .reconcile_positions(self.core.inv_primary(), self.core.inv_hedge(), 0, 0, now_ms);
    }
}

#[cfg(test)]
mod timeout_guard_tests {
    use super::*;
    use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
    use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
    use crate::strategy::basis_core::NormalizedLegBook;

    fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
        VenueMarketSpec {
            venue,
            market: market.to_owned(),
            asset_class: "equity".to_owned(),
            tier: "growth_mode".to_owned(),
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

    fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
        let (b, a, s) = (
            bid.parse().unwrap(),
            ask.parse().unwrap(),
            Decimal::new(50, 0),
        );
        NormalizedLegBook::from_l1(ts, ts, b, s, a, s).unwrap()
    }

    #[tokio::test]
    async fn timeout_exit_min_edge_defers_wide_spread_then_exits_on_tightening_or_2x_cap() {
        let primary = mk_spec(VenueKind::TradeXyz, "xyz:CBRS");
        let hedge = mk_spec(VenueKind::Entropy, "io:CBRS");
        let mut cfg = PairBasisConfig {
            pair_id: "cbrs_timeout_guard".to_owned(),
            primary: primary.clone(),
            hedge: hedge.clone(),
            entry_bp: 10.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 20.0,
            max_notional_usd: 40.0,
            max_order_usd: 50.0,
            max_total_notional_usd: 40.0,
            max_hold_ms: 1_000_000,
            max_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 8.0,
            orphan_unwind_slippage_bps: 25.0,
            daily_loss_limit_pct: 0.05,
            first_leg_override: Some(LegRole::Hedge),
            dual_taker_required: true,
            cross_stablecoin_max_depeg_bps: 30.0,
            cross_stablecoin_max_fx_age_ms: 60_000,
            dry_run: false,
            shm_bbo_path: None,
            shm_depth_path: None,
            leg1_edge_bounded_min_net_bps: Some(1.0),
            passive_exit_wait_ms: 0,
            passive_exit_improve_inside_spread: false,
            passive_exit_cancel_edge_floor_bps: 0.5,
            passive_exit_ioc_bypass_edge_bp: None,
            passive_exit_disable_during_us_rth: false,
            orphan_unwind_cooldown_ms: 0,
            exit_taper_start_ms: None,
            exit_taper_floor_bp: None,
            timeout_exit_min_edge_bp: Some(0.5),
            spread_cost_entry_coeff: 0.0,
            toxicity_guard: Default::default(),
        };
        assert!(cfg.validate().is_err(), "> exit_bp must be rejected");
        cfg.timeout_exit_min_edge_bp = Some(f64::NAN);
        assert!(cfg.validate().is_err(), "NaN must be rejected");
        cfg.timeout_exit_min_edge_bp = Some(-3.0);
        assert!(cfg.validate().is_ok());

        let p = SimVenuePort::new(primary, 200.0).unwrap();
        let h = SimVenuePort::new(hedge, 200.0).unwrap();
        let mut coord =
            PairBasisCoordinator::new(cfg.clone(), p.clone(), h.clone(), 400.0, 20_000, None)
                .unwrap();
        let t0 = 1_700_000_000_000_u64;
        // Short Primary (-0.20), Long Hedge (+0.20) -> exit buys Primary ask, sells Hedge bid.
        coord
            .core
            .reconcile_positions(Decimal::new(-2, 1), Decimal::new(2, 1), t0, t0, t0);

        // 1. At max_hold_ms with -20 bp blown-out spread: defer, clear in_flight, keep entry_open_ms.
        let t_timeout = t0 + 1_000_000;
        p.set_book(mk_book(t_timeout, "100.10", "100.20"));
        h.set_book(mk_book(t_timeout, "100.00", "100.10"));
        let deferred = coord
            .step(t_timeout, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert_eq!(
            deferred,
            PairStepOutcome::Hold {
                reason: "timeout_exit_spread_too_wide".to_owned()
            }
        );
        assert!(!coord.core().in_flight() && coord.core().entry_open_ms() == Some(t0));
        assert_eq!(coord.metrics().timeout_exit_deferrals, 1);
        assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());

        // 2. When spread tightens to -2.0 bp (>= -3.0 bp): executes exit cleanly.
        let t_tight = t_timeout + 1_000;
        p.set_book(mk_book(t_tight, "100.00", "100.02"));
        h.set_book(mk_book(t_tight, "100.00", "100.02"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let exited = coord
            .step(t_tight, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(matches!(
            exited,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ));
        assert_eq!(coord.metrics().executed_exits, 1);

        // 3. Re-open and reach 2x hard cap (2 * max_hold_ms): MUST exit even across -20 bp spread.
        let t1 = t_tight + 5_000;
        coord
            .core
            .reconcile_positions(Decimal::new(-2, 1), Decimal::new(2, 1), t1, t1, t1);
        let t_hard = t1 + 2_000_000;
        p.set_book(mk_book(t_hard, "100.10", "100.20"));
        h.set_book(mk_book(t_hard, "100.00", "100.10"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let forced = coord
            .step(t_hard, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(matches!(
            forced,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ));
        assert_eq!(coord.metrics().executed_exits, 2);
    }
}
