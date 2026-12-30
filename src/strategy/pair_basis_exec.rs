//! Execution & fail-closed shutdown coordinator for [`super::PairBasisConfig`].

#[path = "pair_basis_cash.rs"]
mod cash;
#[path = "pair_basis_entry.rs"]
pub(crate) mod entry;
#[path = "pair_basis_leg2.rs"]
mod leg2;
#[path = "pair_basis_metrics.rs"]
pub(super) mod metrics;
#[path = "pair_basis_paired.rs"]
mod paired;
#[path = "pair_basis_paired_finish.rs"]
pub(super) mod paired_finish;
#[path = "pair_basis_reconcile.rs"]
mod reconcile;
#[path = "pair_basis_route.rs"]
pub(super) mod route;
#[path = "pair_basis_shutdown.rs"]
mod shutdown;
pub(crate) use reconcile::{ReconcileReadError, fresh_monotonic_fence};
pub(crate) use shutdown::{MIN_FLATTEN_SLIPPAGE_BPS, ShutdownBudget, SweepFences};

use super::ids::{OrderIdentityScope, OrderNamespace, OrderPurpose};
use super::{FxQuote, FxScaleTriple, PairBasisConfig, PairBasisMetrics, PairStepOutcome};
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
    pub(super) journal: Option<ExecutionJournal>,
    pub(super) primary: P,
    pub(super) hedge: H,
    dust_qty: Decimal,
    namespace: OrderNamespace,
    seq_counter: u64,
    halted: bool,
    shutdown_state: shutdown::StopState,
    pub(super) route: route::RouteTrace,
    pub(super) pending_position_confirmation: bool,
    pub(super) pending_reconcile_verification: bool,
    deferred_held_read: Option<reconcile::DeferredHeldRead>,
    pub(super) passive_reconcile_at: Option<tokio::time::Instant>,
    pub(super) truncated_passive_end: Option<tokio::time::Instant>,
    pub(super) active_passive_exit: Option<Box<super::passive::nonblocking::PendingPassiveExit>>,
    entry_cooldown_until_ms: u64,
    pub(super) book_order: metrics::BookOrderState,
    pub(super) leg2_jump_tracker: super::leg2_guard::Leg2MidJumpTracker,
    pub(super) arrival_latency: super::leg2_guard::ArrivalLatencyEwma,
    pub(super) metrics: PairBasisMetrics,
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
            shutdown_state: shutdown::StopState::default(),
            route: route::RouteTrace::default(),
            pending_position_confirmation: false,
            pending_reconcile_verification: false,
            deferred_held_read: None,
            passive_reconcile_at: None,
            truncated_passive_end: None,
            active_passive_exit: None,
            entry_cooldown_until_ms: 0,
            book_order: metrics::BookOrderState::default(),
            leg2_jump_tracker: super::leg2_guard::Leg2MidJumpTracker::default(),
            arrival_latency: super::leg2_guard::ArrivalLatencyEwma::default(),
            metrics: PairBasisMetrics::default(),
        })
    }

    pub(super) fn allocate_id(&mut self, leg: LegRole, purpose: OrderPurpose) -> Result<String> {
        let epoch = self
            .journal
            .as_ref()
            .map_or(1, ExecutionJournal::session_epoch);
        let seq = self
            .seq_counter
            .checked_add(1)
            .context("pair sequence exhausted")?;
        let client_order_id = self.namespace.client_id(epoch, leg, purpose, seq)?;
        self.seq_counter = seq;
        Ok(client_order_id)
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

    pub fn observed_arrival_ms(&self) -> Option<f64> {
        self.arrival_latency.ewma_ms()
    }

    pub fn observed_arrival_samples(&self) -> u64 {
        self.arrival_latency.samples()
    }

    pub fn record_execution_arrival_ms(&mut self, sample_ms: f64) {
        self.arrival_latency.record(sample_ms);
        self.metrics.observed_arrival_ewma_ms = self.arrival_latency.ewma_ms();
        self.metrics.observed_arrival_samples = self.arrival_latency.samples();
    }

    pub(super) fn record_passive_exit_route(
        &mut self,
        passive_eligible: bool,
        use_passive_first_leg: bool,
        reason: &str,
    ) {
        if passive_eligible && !use_passive_first_leg {
            self.metrics.passive_exit_ioc_bypasses += 1;
        } else if reason == "arrival_latency_gated" {
            self.metrics.arrival_latency_gated_fallbacks += 1;
        }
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
            false,
            None,
            &mut |_| entry::Inputs {
                now_ms,
                regime,
                fx: fx_quote,
            },
            &mut |_, _| (!allow_new_entry).then_some("portfolio_notional_cap"),
        )
        .await
    }

    pub(crate) async fn step_live_with_valuation_and_daily_loss(
        &mut self,
        clock: &impl Clock,
        mut fx: impl FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
        external_daily_loss: Option<&DailyLossGuard>,
        mut blocked: impl FnMut(u64, entry::SlotValuation) -> Option<&'static str> + Send,
    ) -> Result<PairStepOutcome> {
        let is_eq = route::is_equity_pair(&self.cfg);
        self.step_sampled(
            clock,
            true,
            external_daily_loss,
            &mut |audit| {
                let now_ms = clock.now_unix_ms();
                entry::Inputs {
                    now_ms,
                    regime: route::regime_for(now_ms, is_eq),
                    fx: if audit.requires_cross_stablecoin_peg {
                        fx(&audit.primary_settlement, &audit.hedge_settlement, now_ms)
                    } else {
                        None
                    },
                }
            },
            &mut blocked,
        )
        .await
    }

    async fn step_sampled(
        &mut self,
        clock: &impl Clock,
        live_calendar: bool,
        external_daily_loss: Option<&DailyLossGuard>,
        sample: &mut (impl FnMut(&PairCapabilityAudit) -> entry::Inputs + Send),
        check_blocked: &mut (impl FnMut(u64, entry::SlotValuation) -> Option<&'static str> + Send),
    ) -> Result<PairStepOutcome> {
        self.metrics.ticks += 1;
        self.route.begin(self.seq_counter + 1, live_calendar);
        let out = self
            .evaluate_tick(clock, external_daily_loss, sample, check_blocked)
            .await;
        if self.halted || !self.has_open_position() {
            self.route.end_deferral(
                clock.now_unix_ms(),
                &self.cfg.pair_id,
                if self.halted { "halt" } else { "flat" },
            );
        }
        self.log_route(&out);
        out
    }

    async fn evaluate_tick(
        &mut self,
        clock: &impl Clock,
        external_daily_loss: Option<&DailyLossGuard>,
        sample: &mut (impl FnMut(&PairCapabilityAudit) -> entry::Inputs + Send),
        check_blocked: &mut (impl FnMut(u64, entry::SlotValuation) -> Option<&'static str> + Send),
    ) -> Result<PairStepOutcome> {
        if self.halted {
            return Ok(PairStepOutcome::HaltedRisk {
                reason: "coordinator_halted".to_owned(),
            });
        }
        if self.active_passive_exit.is_some() {
            return self.step_active_passive_exit(clock, sample).await;
        }
        let (raw_primary, hedge_book, fetch_ms, fetch_floor_ms) =
            match self.fetch_books_or_single_leg_rescue(clock, sample).await? {
                entry::BookFetchOutcome::Both(p, h, fms, floor) => (p, h, fms, floor),
                entry::BookFetchOutcome::Early(out) => return Ok(out),
            };
        let mut decision = sample(&self.audit);
        let now_ms = decision.now_ms.max(fetch_floor_ms);
        decision.now_ms = decision.now_ms.max(fetch_ms);
        let entry::Inputs {
            regime,
            fx: fx_quote,
            ..
        } = decision;
        let entry::ReadyPrimaryBook {
            scales: fx_scales,
            fx_entry_blocked_reason,
            fx_parity_fallback,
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
        self.record_leg2_jump_sample(now_ms, &raw_primary, &hedge_book, admission);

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
        let primary_fx_untrusted = corrupt_fx_fallback || fx_entry_blocked_reason.is_some();
        let funding_clock = self.venue_funding_sample(now_ms);
        let oracle_inputs = self.venue_oracle_inputs(
            now_ms,
            fx_scales.mid,
            primary_fx_untrusted,
            &eval_primary,
            &hedge_book,
        );
        let missing_funding_block = (self.cfg.market_meta.require_fresh_funding_for_entry
            && self.cfg.market_meta.funding_settlement.enabled
            && funding_clock.is_none())
        .then_some("funding_sample_missing_or_stale");
        let entry_block_reason = if self.has_pending_position_confirmation() {
            Some("pending_position_confirmation")
        } else {
            fx_block_reason.or(missing_funding_block)
        };

        let effective_exit_bp = self.effective_exit_bp(now_ms);
        self.core.set_exit_bp(effective_exit_bp);
        let floor_px =
            metrics::hedge_valuation_floor_px(&hedge_book, self.book_order.last_mid.mid_px);
        let action = self.core.on_books_with_context(
            BasisCoreBooksInput {
                now_ms,
                primary: &eval_primary,
                hedge: &hedge_book,
                daily_loss: external_daily_loss.unwrap_or(&self.daily_loss),
                primary_lease_ok: true,
                reference_oracle_px: oracle_inputs.reference_oracle_px,
                regime,
            },
            BasisMarketContext {
                funding_clock,
                reference_oracles: (!oracle_inputs.reference_oracles.is_empty())
                    .then_some(oracle_inputs.reference_oracles.as_slice()),
                entry_block_reason,
                oracle_entry_block_reason: oracle_inputs.oracle_entry_block_reason,
                quote_block_reason: admission.entry_block_reason,
                exit_refresh_quotes_ordered: admission.exit_refresh_quotes_ordered,
                hedge_quote_blocked: admission.hedge_quote_blocked,
                primary_entry_receipt_ms: admission.primary_effective_receipt_ms,
                hedge_entry_receipt_ms: admission.hedge_effective_receipt_ms,
                hedge_valuation_floor_px: floor_px,
                corrupt_fx_fallback,
                block_voluntary_exit: fx_parity_fallback,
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
                let s = fx_scales.for_primary_side(is_buy);
                self.execute_single_reduce(
                    LegRole::Primary,
                    is_buy,
                    qty,
                    limit_price / s,
                    s,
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
                let second_leg = self.resolved_first_leg().other();
                let action_scale = fx_scales.for_primary_side(direction_primary_buy);
                let had_oracle_at_decision = oracle_inputs.reference_oracle_px.is_some()
                    || !oracle_inputs.reference_oracles.is_empty();
                let entry_guard = (!self.cfg.dry_run).then_some(entry::Guard {
                    decision,
                    slot_valuation,
                    sample,
                    check_blocked,
                    raw_primary: &raw_primary,
                    primary: &eval_primary,
                    hedge: &hedge_book,
                    admission,
                    second_leg,
                    fx_scales,
                    market_meta: super::market_meta::EntryMarketMetaDecision {
                        direction_primary_buy,
                        primary_price_scale: fx_scales.mid,
                        had_funding_at_decision: funding_clock.is_some(),
                        had_oracle_at_decision,
                    },
                    dispatch_plan: None,
                });
                let out = self
                    .execute_paired_order(
                        "enter",
                        direction_primary_buy,
                        qty,
                        primary_limit_px / action_scale,
                        hedge_limit_px,
                        false,
                        false,
                        Some((raw_edge_bp, req_edge_bp)),
                        action_scale,
                        fx_quote.filter(|_| fx_entry_blocked_reason.is_none()),
                        &raw_primary,
                        &eval_primary,
                        &hedge_book,
                        admission,
                        now_ms,
                        decision.regime,
                        clock,
                        entry_guard,
                        None,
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
                let action_scale = fx_scales.for_primary_side(direction_primary_buy);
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
                        primary_limit_px: primary_limit_px / action_scale,
                        hedge_limit_px,
                        primary_price_scale: action_scale,
                    });
                    if l2_edge_bp.is_none_or(|edge| edge < min_timeout_edge_bp) {
                        self.clear_in_flight_no_fill(now_ms);
                        self.metrics.timeout_exit_deferrals += 1;
                        self.route.note_deferral(now_ms, hold_ms, &self.cfg.pair_id);
                        return Ok(PairStepOutcome::Hold {
                            reason: "timeout_exit_spread_too_wide".to_owned(),
                        });
                    }
                }
                self.route
                    .end_deferral(now_ms, &self.cfg.pair_id, "exit_signal");
                self.metrics.signals_exit += 1;
                let out = self
                    .execute_paired_order(
                        "exit",
                        direction_primary_buy,
                        qty,
                        primary_limit_px / action_scale,
                        hedge_limit_px,
                        true,
                        timed_out,
                        None,
                        action_scale,
                        fx_quote.filter(|_| !fx_parity_fallback && !corrupt_fx_fallback),
                        &raw_primary,
                        &eval_primary,
                        &hedge_book,
                        admission,
                        now_ms,
                        decision.regime,
                        clock,
                        None,
                        Some(sample),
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
#[path = "pair_basis_timeout_guard_tests.rs"]
mod timeout_guard_tests;
