//! Execution & fail-closed shutdown coordinator for [`super::PairBasisConfig`].

#[path = "pair_basis_metrics.rs"]
mod metrics;
#[path = "pair_basis_paired.rs"]
mod paired;
#[path = "pair_basis_shutdown.rs"]
mod shutdown;

use super::{FxQuote, PairBasisConfig, PairBasisMetrics, PairStepOutcome, scale_book_prices};
use crate::daily_loss::{DailyLossGuard, DailyLossSnapshot, utc_day_from_ms};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, PairCapabilityAudit, VenueAccountState, VenueOrderReq,
    VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine};
use crate::strategy::kalman_basis::SessionRegime;
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::path::PathBuf;

/// Exchange-agnostic paired-venue basis coordinator.
pub struct PairBasisCoordinator<P: VenuePort, H: VenuePort> {
    pub(super) cfg: PairBasisConfig,
    audit: PairCapabilityAudit,
    core: BasisCoreEngine,
    daily_loss: DailyLossGuard,
    portfolio_managed_daily_loss: bool,
    journal: Option<ExecutionJournal>,
    pub(super) primary: P,
    pub(super) hedge: H,
    dust_qty: Decimal,
    seq_counter: u64,
    halted: bool,
    entry_cooldown_until_ms: u64,
    last_mid_px: f64,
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
            false,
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
    ) -> Result<Self> {
        Self::new_inner(
            cfg,
            primary,
            hedge,
            initial_equity_usd,
            today_utc_day,
            journal,
            None,
            true,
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
        portfolio_managed_daily_loss: bool,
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
        let core = BasisCoreEngine::new(core_cfg, constraints)?;
        let daily_loss = DailyLossGuard::open(
            daily_loss_path,
            cfg.daily_loss_limit_pct,
            initial_equity_usd,
            today_utc_day,
        )?;
        Ok(Self {
            cfg,
            audit,
            core,
            daily_loss,
            portfolio_managed_daily_loss,
            journal,
            primary,
            hedge,
            dust_qty,
            seq_counter: 0,
            halted: false,
            entry_cooldown_until_ms: 0,
            last_mid_px: 0.0,
            metrics: PairBasisMetrics::default(),
        })
    }

    pub fn config(&self) -> &PairBasisConfig {
        &self.cfg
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

    /// Current gross open notional (USD) on this pair estimated at the latest observed hedge mid.
    pub fn open_notional_usd(&self) -> f64 {
        let max_qty = self
            .core
            .inv_primary()
            .abs()
            .max(self.core.inv_hedge().abs())
            .to_f64()
            .unwrap_or(0.0);
        if max_qty > 0.0 && self.last_mid_px.is_finite() && self.last_mid_px > 0.0 {
            max_qty * self.last_mid_px
        } else {
            0.0
        }
    }

    pub async fn reconcile_from_venues(
        &mut self,
        now_ms: u64,
    ) -> Result<(VenueAccountState, VenueAccountState)> {
        let (p_res, h_res) = tokio::join!(
            self.primary.fetch_account(now_ms),
            self.hedge.fetch_account(now_ms)
        );
        let p_acct = p_res.context("failed to query primary venue account")?;
        let h_acct = h_res.context("failed to query hedge venue account")?;
        ensure!(
            p_acct.is_authoritative && h_acct.is_authoritative,
            "cannot reconcile from non-authoritative account state"
        );
        if p_acct.open_orders_count != 0 || h_acct.open_orders_count != 0 {
            self.halted = true;
            bail!(
                "unexpected open orders during IOC reconciliation: primary={}, hedge={}",
                p_acct.open_orders_count,
                h_acct.open_orders_count
            );
        }
        self.core
            .reconcile_positions(p_acct.position_qty, h_acct.position_qty, 0, 0, now_ms);
        if !self.portfolio_managed_daily_loss {
            let total_eq = p_acct.equity_usd + h_acct.equity_usd;
            if let Err(err) = self.daily_loss.check(total_eq, utc_day_from_ms(now_ms)) {
                self.halted = true;
                return Err(err);
            }
        }
        Ok((p_acct, h_acct))
    }

    fn next_client_id(&mut self, leg: LegRole) -> String {
        self.seq_counter = self.seq_counter.saturating_add(1);
        let epoch = self
            .journal
            .as_ref()
            .map(ExecutionJournal::session_epoch)
            .unwrap_or(1);
        format!("pb-{epoch:04x}-{}-{:08x}", leg.as_str(), self.seq_counter)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_leg(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        tif: OrderTimeInForce,
        reduce_only: bool,
        now_ms: u64,
    ) -> Result<VenueOrderResult> {
        let client_order_id = self.next_client_id(leg);
        let req = VenueOrderReq {
            client_order_id,
            is_buy,
            qty,
            limit_price,
            tif,
            reduce_only,
        };
        // Journal-before-wire: refuse dispatch if durable write fails.
        self.journal_pending(leg, &req, now_ms)?;
        let venue_id = match leg {
            LegRole::Primary => self.cfg.primary.venue.as_str(),
            LegRole::Hedge => self.cfg.hedge.venue.as_str(),
        };
        let res = match leg {
            LegRole::Primary => self.primary.submit_order(&req).await,
            LegRole::Hedge => self.hedge.submit_order(&req).await,
        }
        .with_context(|| format!("{} venue ({venue_id}) submit_order failed", leg.as_str()))?;
        if !matches!(
            res.status,
            VenueOrderStatus::UncertainTimeout | VenueOrderStatus::Resting
        ) {
            self.journal_terminal(&res, now_ms)?;
        }
        Ok(res)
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
        self.metrics.ticks += 1;
        if self.halted {
            return Ok(PairStepOutcome::HaltedRisk {
                reason: "coordinator_halted".to_owned(),
            });
        }

        let (p_book_res, h_book_res) = tokio::join!(
            self.primary.fetch_book(now_ms),
            self.hedge.fetch_book(now_ms)
        );
        let raw_primary = match p_book_res {
            Ok(book) => book,
            Err(err) => {
                self.metrics.book_errors += 1;
                return Ok(PairStepOutcome::Hold {
                    reason: format!("primary_book_error:{err}"),
                });
            }
        };
        let hedge_book = match h_book_res {
            Ok(book) => book,
            Err(err) => {
                self.metrics.book_errors += 1;
                return Ok(PairStepOutcome::Hold {
                    reason: format!("hedge_book_error:{err}"),
                });
            }
        };

        let (primary_price_scale, fx_entry_blocked_reason) = self.cfg.resolve_fx_scale(
            self.audit.requires_cross_stablecoin_peg,
            fx_quote,
            now_ms,
        )?;
        let eval_primary = if primary_price_scale == Decimal::ONE {
            raw_primary.clone()
        } else {
            scale_book_prices(&raw_primary, primary_price_scale)?
        };

        if let (Some(p_bid), Some(p_ask), Some(h_bid), Some(h_ask)) = (
            eval_primary.bid_px.to_f64(),
            eval_primary.ask_px.to_f64(),
            hedge_book.bid_px.to_f64(),
            hedge_book.ask_px.to_f64(),
        ) && p_ask > 0.0
            && h_ask > 0.0
        {
            let first_valid_book = self.last_mid_px <= 0.0;
            self.last_mid_px = 0.5 * (h_bid + h_ask);
            let long_p_short_h = ((h_bid - p_ask) / p_ask) * 10_000.0;
            let short_p_long_h = ((p_bid - h_ask) / h_ask) * 10_000.0;
            if first_valid_book || long_p_short_h > self.metrics.best_long_primary_edge_bp {
                self.metrics.best_long_primary_edge_bp = long_p_short_h;
            }
            if first_valid_book || short_p_long_h > self.metrics.best_short_primary_edge_bp {
                self.metrics.best_short_primary_edge_bp = short_p_long_h;
            }
        }

        let effective_exit_bp = self.effective_exit_bp(now_ms);
        self.core.set_exit_bp(effective_exit_bp);
        let action = self.core.on_books(BasisCoreBooksInput {
            now_ms,
            primary: &eval_primary,
            hedge: &hedge_book,
            daily_loss: &self.daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime,
        });

        match action {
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
                self.execute_single_reduce(
                    LegRole::Primary,
                    is_buy,
                    qty,
                    limit_price / primary_price_scale,
                    raw_primary.receipt_ms,
                    hedge_book.receipt_ms,
                    now_ms,
                )
                .await
            }
            BasisCoreAction::EmergencyReduceHedge {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                self.execute_single_reduce(
                    LegRole::Hedge,
                    is_buy,
                    qty,
                    limit_price,
                    raw_primary.receipt_ms,
                    hedge_book.receipt_ms,
                    now_ms,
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
                if !allow_new_entry {
                    self.clear_in_flight_no_fill(now_ms);
                    return Ok(PairStepOutcome::Hold {
                        reason: "portfolio_notional_cap".to_owned(),
                    });
                }
                if now_ms < self.entry_cooldown_until_ms {
                    self.clear_in_flight_no_fill(now_ms);
                    self.metrics.cooldown_blocks += 1;
                    return Ok(PairStepOutcome::Hold {
                        reason: "orphan_unwind_cooldown".to_owned(),
                    });
                }
                if let Some(block) = fx_entry_blocked_reason {
                    self.clear_in_flight_no_fill(now_ms);
                    self.metrics.fx_blocks += 1;
                    return Ok(PairStepOutcome::Hold { reason: block });
                }
                self.metrics.signals_enter += 1;
                if self.cfg.dry_run {
                    self.clear_in_flight_no_fill(now_ms);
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
                        now_ms,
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
                        now_ms,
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
